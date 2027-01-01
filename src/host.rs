//! The ElispHost: the elisp object heap, the symbol obarray, dynamic binding,
//! and the primitive subrs — reached from fusevm's extension handler. elisprs
//! has no VM; fusevm executes the lowered bytecode and calls back here.
//!
//! Functions (subrs AND user closures) are heap objects; a symbol's function
//! cell holds a `Value` pointing at one. A user closure carries a precompiled
//! `fusevm::Chunk` body, so calling it = running that chunk on a (nested) fusevm
//! VM. Binding is dynamic this milestone (classic elisp; lexical is next): a
//! `let`/closure param saves the symbol's value cell on `specstack` and restores
//! it on unwind.
//!
//! Re-entrancy: a subr that calls back into elisp (`funcall`/`mapcar`/…) must not
//! hold the host borrow while the callee runs. [`call_function`] is the single
//! re-entrant entry point and only ever borrows the host for short, nested-free
//! operations.

use crate::chars;
use crate::effects::{same_cell, Arena, Expansion};
use fusevm::{Chunk, NumOp, VMResult, Value, VM};
use indexmap::IndexMap;
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Weak};

/// Sentinel prefix marking the AOT heap image stashed in `chunk.names`.
pub const HEAP_IMAGE_TAG: &str = "\u{0}ELHEAP\u{0}";

/// Largest valid character code (`(max-char)` in Emacs 30.2 = #x3FFFFF). Char
/// indices into a char-table run `0..=MAX_CHAR`.
pub const MAX_CHAR: u32 = 0x3F_FFFF;

/// A serializable mirror of a heap object — everything except `Subr` (a native
/// fn pointer, re-installed by `install`). Used to ship the user/prelude heap
/// into an AOT object so `Value::Obj` handles resolve in the AOT-runtime host.
#[derive(Serialize, Deserialize, Clone)]
pub enum SerObj {
    Cons(Value, Value),
    Symbol {
        name: String,
        value: Option<Value>,
        function: Option<Value>,
        special: bool,
        #[serde(default)]
        buffer_local_auto: bool,
        #[serde(default)]
        alias_of: Option<u32>,
        /// Whether the global obarray maps `name` to *this* symbol.
        ///
        /// An uninterned symbol (a `make-symbol`/gensym result, a lambda
        /// parameter, a `let` binding in a macro body) has a name but no obarray
        /// entry. Without this flag the image cannot tell the two apart, and
        /// re-interning every symbol on import silently rebinds the global name
        /// to the uninterned copy: the prelude binds a local named `exp`
        /// (`prelude.rs`), so a cache hit used to shadow the `exp` builtin with a
        /// symbol that has no function cell — `(exp 1)` answered `void-function`
        /// on a warm cache and worked on a cold one.
        #[serde(default)]
        interned: bool,
    },
    Vector(Vec<Value>),
    Record(Vec<Value>),
    BoolVector(Vec<bool>),
    HashTable {
        test: u8,
        /// Slots in allocation order, `None` for a freed one — the shape
        /// [`Obj::HashTable`] stores, because slot order and the free list are
        /// observable through `maphash` and the printer.
        slots: Vec<Option<(Value, Value)>>,
        /// Freed slot indices, newest last — the order `puthash` pops them in.
        free: Vec<u32>,
        size: usize,
        weakness: Value,
        /// `(NAME TESTFN HASHFN)` for a `define-hash-table-test` table.
        /// Appended at the END of the variant on purpose: bincode encodes a
        /// struct variant's fields in declaration order, so inserting one
        /// mid-variant misdecodes an older image (`cache::SHARD_FORMAT_VERSION`
        /// is bumped alongside it anyway).
        user_test: Option<(Value, Value, Value)>,
    },
    CharTable {
        subtype: Value,
        default: Value,
        parent: Value,
        extra: Vec<Value>,
        /// The tree, flattened by [`CharTable::flatten`].
        contents: Vec<CtSer>,
        /// The cached ASCII slot when it is a plain value; `None` when it is
        /// the tree's depth-3 table.
        ascii: Option<Value>,
    },
    Closure {
        required: Vec<u32>,
        optional: Vec<u32>,
        rest: Option<u32>,
        body: Chunk,
        is_macro: bool,
        /// The captured lexical environment, innermost binding first, as
        /// `(symbol-handle, value)`, the value None for a local special
        /// declaration. A closure without its captures is a closure whose body
        /// cannot run.
        #[serde(default)]
        env: Vec<(u32, Option<Value>)>,
        /// Dynamic-binding closure — see [`Obj::Closure::dynamic`].
        #[serde(default)]
        dynamic: bool,
        /// The closure's printable source: its arglist as written and its body
        /// forms ([`ClosureSrc`]). Both are ordinary heap `Value`s already in
        /// this image, so they cost handles, not a second encoding.
        ///
        /// Omitting them was a silent wrong answer, not a missing feature: the
        /// closure still *ran*, but printed as `#[nil () (t)]` because the
        /// importer rebuilt it with `ClosureSrc::default()`. That hit both
        /// non-interpreted paths — an `--aot-exe` binary, and the ordinary rkyv
        /// script cache from the second run onward:
        ///
        /// ```text
        /// (princ (prin1-to-string (lambda (x) (* x 2))))   ; lexical-binding: t
        ///   emacs 30.2   #[(x) ((* x 2)) (t)]
        ///   cold run     #[(x) ((* x 2)) (t)]
        ///   cache hit    #[nil () (t)]        <- source gone
        /// ```
        ///
        /// `#[serde(default)]` only helps the AOT image, which is serde_json and
        /// therefore self-describing. bincode — the script cache's encoding —
        /// reads fields positionally and ignores the attribute entirely, so a
        /// heap image written before these fields does NOT load: the decode runs
        /// off the end of the closure and into the next object. That is why
        /// `cache::SHARD_FORMAT_VERSION` is bumped to 6 alongside this field;
        /// the header check rejects a stale shard before any inner decode.
        #[serde(default)]
        arglist: Value,
        /// See `arglist`.
        #[serde(default)]
        src_body: Vec<Value>,
    },
    Bignum(BigInt),
    /// A string object ([`Obj::Str`]). Appended at the END of the enum on
    /// purpose: bincode encodes a variant by its ordinal, so inserting one
    /// mid-enum renumbers every later variant and misdecodes an older image.
    /// (`cache::SHARD_FORMAT_VERSION` is bumped alongside it anyway, since a
    /// pre-`Str` image's string literals are transients the new build would not
    /// accept as objects.)
    Str(String),
    /// A private obarray: its symbols by name. An abbrev table is one.
    Obarray(Vec<(String, u32)>),
}

/// Extension-op IDs emitted by the compiler and dispatched here.
pub mod ops {
    pub const TRUTHY: u16 = 0; // pop v; push Bool(elisp-truthy(v))
    pub const CALL: u16 = 1; // arg=argc; stack [sym, args...] -> result
    pub const GETVAR: u16 = 2; // pop sym; push value cell
    pub const SETVAR: u16 = 3; // pop val, pop sym; set value cell; push val
    pub const FSET: u16 = 4; // pop def, pop sym; set function cell; push sym
    pub const SPECBIND: u16 = 5; // pop sym, pop val; bind into current scope (BIND1)
    pub const LETBIND: u16 = 6; // wide n: open scope; pop n (val,sym) pairs; bind all
    pub const UNBIND: u16 = 7; // wide: close the innermost scope (keep stack value)
    pub const SCOPE_OPEN: u16 = 8; // open an empty lexical scope (for let*)
    pub const MAKE_CLOSURE: u16 = 9; // pop a closure template; push one capturing the env
    pub const DBG_LINE: u16 = 10; // DAP statement marker (debug only): fire dap::check_line
    pub const CHECK_ARITY: u16 = 11; // arg=argc; pop sym; signal if it names a subr rejecting argc
    pub const DEFVAR_INIT: u16 = 12; // pop val, pop sym; set value cell only if void; push val
}

pub type SubrFn = fn(&mut ElispHost, &[Value]) -> Result<Value, String>;

/// One dynamic (`let`) binding recorded on the specstack, restored by `unbind_to`.
#[derive(Clone)]
enum SpecEntry {
    /// A binding of a symbol's global (default) value cell: (sym, the buffer
    /// current when it was bound, previous value). The buffer matters for an
    /// automatically buffer-local variable bound this way (SPECPDL_LET_DEFAULT):
    /// a `setq` in that same buffer sets the default rather than making a local.
    Global(u32, usize, Option<Value>),
    /// A binding of a buffer-local slot, matching Emacs `let` over a buffer-local
    /// variable: (sym, buffer index, previous local slot). The previous slot is
    /// `None` when no local existed (a temporary local created for the binding's
    /// extent) or `Some(prev)` when one did.
    Local(u32, usize, Option<Option<Value>>),
}

/// A parsed lambda list (symbol handles).
pub struct Params {
    pub required: Vec<u32>,
    pub optional: Vec<u32>,
    pub rest: Option<u32>,
}

/// One lexical binding: a `symbol → value` cell plus a link to the rest of the
/// environment. The environment is a persistent singly-linked list — each
/// binding conses a fresh node onto the front (matching Emacs's lexical
/// environment alist). A closure captures the current head (`Rc` clone); later
/// bindings cons *new* heads, so they are invisible to an already-captured
/// closure. `setq` mutates the found cell in place (via `RefCell`), so a
/// binding shared by a closure and its enclosing body updates for both.
pub struct Scope {
    sym: u32,
    /// The binding's value CELL, shared rather than owned.
    ///
    /// A closure captures a *pruned* copy of the chain (see
    /// [`ElispHost::instantiate_closure`]), which means the same binding is
    /// reachable through two different `Scope` nodes. Emacs's interpreted
    /// environment is an alist and its pruning is `(mapcar (lambda (fv) (assq fv
    /// env)) …)`, which re-uses the very cons cells — so a `setq` through the
    /// closure is visible in the enclosing body and vice versa:
    ///
    /// ```text
    /// (let ((n 1)) (funcall (lambda () (setq n 2))) n)   ; => 2
    /// ```
    ///
    /// An owned `RefCell<Value>` per node would give the closure a private copy
    /// and answer 1.
    val: Rc<RefCell<Value>>,
    parent: Lex,
    /// A bare SYMBOL in Emacs's environment rather than a `(SYMBOL . VALUE)`
    /// binding: what eval.c `Fdefvar` conses on for a value-less `(defvar
    /// SYMBOL)`, declaring SYMBOL dynamically bound for the rest of the scope.
    /// It binds nothing, so lookups and `setq` pass over it.
    special: bool,
}
pub type Lex = Option<Rc<Scope>>;

impl Scope {
    /// A single binding, linked in front of `parent`.
    pub(crate) fn new(sym: u32, val: Value, parent: Lex) -> Self {
        Scope {
            sym,
            val: Rc::new(RefCell::new(val)),
            parent,
            special: false,
        }
    }

    /// A local special declaration of SYM, linked in front of `parent`.
    pub(crate) fn declaration(sym: u32, parent: Lex) -> Self {
        Scope {
            special: true,
            ..Scope::new(sym, Value::Undef, parent)
        }
    }
    /// Whether this node is a local special declaration, not a binding.
    pub(crate) fn is_declaration(&self) -> bool {
        self.special
    }

    /// A node re-using an existing binding's value cell — the pruned-capture
    /// counterpart of Emacs's `(assq fv env)`, which hands back the same cons.
    pub(crate) fn sharing(sym: u32, val: Rc<RefCell<Value>>, parent: Lex) -> Self {
        Scope {
            sym,
            val,
            parent,
            special: false,
        }
    }

    /// The bound symbol's arena handle.
    pub(crate) fn sym_handle(&self) -> u32 {
        self.sym
    }
    /// The binding's current value.
    pub(crate) fn value(&self) -> Value {
        self.val.borrow().clone()
    }
    /// The binding's value cell, for a capture that must share it.
    pub(crate) fn value_cell(&self) -> Rc<RefCell<Value>> {
        Rc::clone(&self.val)
    }
    /// The enclosing scope.
    pub(crate) fn parent_lex(&self) -> Lex {
        self.parent.clone()
    }

    fn lookup(self: &Rc<Scope>, sym: u32) -> Option<Value> {
        let mut cur = Some(self.clone());
        while let Some(s) = cur {
            // Head is the newest binding: the first match down the chain
            // shadows older same-name bindings (Emacs lexical `let*`).
            if s.sym == sym && !s.special {
                return Some(s.val.borrow().clone());
            }
            cur = s.parent.clone();
        }
        None
    }
    fn set(self: &Rc<Scope>, sym: u32, val: &Value) -> bool {
        let mut cur = Some(self.clone());
        while let Some(s) = cur {
            // Newest binding wins (see `lookup`): `setq` updates the most
            // recently established cell for the symbol.
            if s.sym == sym && !s.special {
                *s.val.borrow_mut() = val.clone();
                return true;
            }
            cur = s.parent.clone();
        }
        false
    }
    /// eval.c `Flet`'s `Fmemq (var, Vinternal_interpreter_environment)`: a
    /// local special declaration of SYM is in force.
    fn declares_special(self: &Rc<Scope>, sym: u32) -> bool {
        let mut cur = Some(self.clone());
        while let Some(s) = cur {
            if s.sym == sym && s.special {
                return true;
            }
            cur = s.parent.clone();
        }
        false
    }
    /// Whether the chain holds a lexical binding (not only declarations).
    pub(crate) fn has_bindings(self: &Rc<Scope>) -> bool {
        let mut cur = Some(self.clone());
        while let Some(s) = cur {
            if !s.special {
                return true;
            }
            cur = s.parent.clone();
        }
        false
    }
}

#[derive(Clone)]
pub struct SymbolData {
    pub name: String,
    pub value: Option<Value>,
    pub function: Option<Value>, // points at an Obj::Subr / Obj::Closure / alias symbol
    pub special: bool,
    /// Set by `make-variable-buffer-local`: any `set`/`setq` in a buffer that has
    /// no local binding yet automatically creates one (Emacs "automatically
    /// buffer-local"). Persisted in the AOT heap image so a cache hit keeps it.
    pub buffer_local_auto: bool,
    /// Set by `defvaralias`: this symbol is a variable alias forwarding all value
    /// operations to the base symbol at this arena handle (Emacs `SYMBOL_VARALIAS`).
    /// `None` for an ordinary variable. Chains are followed by `indirect_var`.
    pub alias_of: Option<u32>,
}

#[derive(Clone)]
pub enum Obj {
    Cons(Value, Value),
    Symbol(SymbolData),
    Vector(Vec<Value>),
    /// An Emacs record (`record`/`make-record`, `#s(NAME …)`). Slot 0 holds the
    /// type symbol (the bare NAME, exactly as passed — `(aref rec 0)` returns it),
    /// slots 1.. hold the fields. A record is a *distinct* type from a vector:
    /// `recordp` is true and `vectorp` is nil, and — unlike a vector — a record is
    /// NOT a sequence (`vconcat`/`append`/`mapcar` signal `sequencep`), only
    /// `aref`/`aset`/`length`/`copy-sequence` apply. This is the storage for every
    /// `cl-defstruct` instance (and the cl-generic/EIEIO class descriptors built on
    /// them), whose slot 0 is the struct type symbol.
    Record(Vec<Value>),
    /// An Emacs bool-vector (`make-bool-vector`/`bool-vector`, `#&N"…"`). Each
    /// element is `t` or `nil`; stored one `bool` per element (the LSB-first byte
    /// packing is materialized only for the `#&N"…"` printed/read form). A
    /// bool-vector is an array and a sequence (so `aref`/`aset`/`length`/`elt`/
    /// `append`/`mapcar` apply) but NOT a vector (`vectorp` is nil).
    BoolVector(Vec<bool>),
    /// An elisp STRING object.
    ///
    /// An Emacs string is a mutable object with identity: `aset`,
    /// `store-substring` and `clear-string` write through *every* reference to
    /// it, and `eq` compares the object rather than the text. `Value::Str`
    /// cannot model that. It is an `Arc<String>` *value*, and the only way to
    /// write through a shared `Arc` is `Arc::make_mut`, which copies whenever
    /// the buffer is shared — so the write would land on a private copy and be
    /// invisible to every alias, which is the opposite of what Emacs does:
    ///
    /// ```text
    /// (let* ((a (copy-sequence "ab")) (b a)) (aset a 0 ?z) b)   ; => "zb"
    /// ```
    ///
    /// A string therefore lives in the arena like every other elisp object, and
    /// the arena handle IS its identity — the same thing that makes `eq` work
    /// for conses. Emacs 30 removed pure space, so this holds for a *literal*
    /// too: `(progn (defun f () "ab") (aset (f) 0 ?z) (f))` answers `"zb"`,
    /// which is why the reader allocates one cell per string literal and the
    /// compiler loads that handle as the constant.
    ///
    /// The payload stays an `Arc<String>` so [`ElispHost::str_view`] can hand a
    /// builtin a plain `Value::Str` of the current text for the price of a
    /// refcount bump rather than a copy. A write installs a fresh `Arc` and
    /// carries the string's text-property entry over to it
    /// ([`ElispHost::set_string_text`]).
    Str(Arc<String>),
    Subr {
        name: String,
        min: usize,
        max: Option<usize>,
        f: SubrFn,
    },
    Closure {
        params: Rc<Params>,
        body: Rc<Chunk>,
        is_macro: bool,
        /// Captured lexical environment (`None` for a template / dynamic macro).
        env: Lex,
        /// Dynamic-binding closure (`lexical-binding` nil): it captures nothing,
        /// binds its parameters on the specstack, and runs its body in dynamic
        /// mode, so every free variable resolves through the symbols' value cells
        /// at *call* time. Emacs prints such a function with a `nil` environment
        /// (`#[(y) (x) nil]`) where a lexical one with no captures prints `(t)`.
        dynamic: bool,
        /// The closure's *source*: its arglist and its body forms, kept so it can
        /// print the way Emacs prints an interpreted closure —
        /// `#[(x) ((list x x)) (t)]` — rather than as an opaque `#<closure>`.
        /// Emacs's interpreted closure is its source; elisprs lowers the body to a
        /// `Chunk`, so the forms would otherwise be gone. Shared (`Rc`) with every
        /// instance made from the same template, so capturing a closure in a loop
        /// does not copy the source.
        src: Rc<ClosureSrc>,
    },
    /// An elisp hash table; see [`ElHashTable`] for the slot model.
    HashTable(ElHashTable),
    /// An Emacs char-table (`make-char-table`). Maps char codes `0..=MAX_CHAR`
    /// to values, with a `subtype` symbol, a `default` slot, an optional `parent`
    /// char-table for lookup fallback, and `extra` slots. See [`CharTable`].
    CharTable(CharTable),
    /// An editing buffer object (`get-buffer-create`/`generate-new-buffer`). The
    /// payload is the index into `ElispHost::buffers`, which is stable for the
    /// buffer's whole lifetime (killed buffers keep their slot, marked dead by a
    /// `None` name). Buffer objects are runtime-only and never serialized.
    Buffer(usize),
    /// A general marker object (`make-marker`/`point-marker`/`copy-marker`). The
    /// payload is shared (`Rc<RefCell<..>>`) with the buffer's live-marker registry
    /// so a single edit updates every reference; see [`MarkerData`]. Runtime-only,
    /// never serialized.
    Marker(Rc<RefCell<MarkerData>>),
    Overlay(Rc<RefCell<OverlayData>>),
    /// A window, frame or saved window configuration: an index into the
    /// host's tables (see [`crate::window`]). Runtime-only, never serialized.
    Window(usize),
    Frame(usize),
    WindowConfig(usize),
    /// A finalizer (`make-finalizer`): holds FUNCTION, which alloc.c calls once
    /// the finalizer becomes unreachable during garbage collection. elisprs has
    /// no collector, so the function is held and never called, as in an Emacs
    /// session that never collects the object. Runtime-only.
    Finalizer(Value),
    /// A first-class obarray (`obarray-make`): a private namespace of interned
    /// symbols. Each name maps to a distinct symbol arena id created via
    /// [`ElispHost::make_symbol`], so a private obarray's symbols never collide
    /// with the global ones. The single global obarray (the value of the
    /// `obarray` variable) is the one with `global == true`; its symbol set is
    /// `ElispHost::obarray`, not `symbols`. See [`ObarrayData`].
    Obarray(ObarrayData),
    /// An integer too large for a fixnum. Emacs has no fixed-width integers: an
    /// arithmetic result that leaves fixnum range (±2^61, see
    /// `most-positive-fixnum`) becomes a bignum, and stays exact. `type-of` still
    /// answers `integer` — bignum-ness is an implementation detail of the same
    /// type, which is why `integerp` accepts these and `fixnump` does not.
    ///
    /// Never in fixnum range: [`ElispHost::make_integer`] is the only constructor
    /// and it demotes a small value back to `Value::Int`, so `eql`/`equal` can
    /// compare a bignum against a fixnum by value without a cross-representation
    /// case, and two equal bignums always have the same printed form.
    Bignum(BigInt),
}

/// An `Obj::Obarray` payload. A private obarray owns its `symbols` map
/// (name → symbol arena id); the global obarray (`global == true`) leaves
/// `symbols` empty and routes every operation to `ElispHost::obarray`.
#[derive(Clone)]
pub struct ObarrayData {
    pub symbols: HashMap<String, u32>,
    pub global: bool,
}

impl ObarrayData {
    /// The symbols in the order they were created, which is that of their ids.
    fn entries(&self) -> Vec<(String, u32)> {
        let mut entries: Vec<_> = self
            .symbols
            .iter()
            .map(|(n, &id)| (n.clone(), id))
            .collect();
        entries.sort_unstable_by_key(|&(_, id)| id);
        entries
    }
}

/// The mutable state of an Emacs marker. A marker points into a buffer at a
/// 1-based `pos`; `buffer` is the buffer's slot index, or `None` for a detached
/// marker (`make-marker`, or `set-marker … nil`) whose `pos` is meaningless.
/// `insertion_type` t means text inserted exactly at the marker moves the marker
/// past it (nil = the marker stays before the inserted text). The `Rc<RefCell>`
/// is shared between the `Obj::Marker` and the owning buffer's `markers` list, so
/// [`ElispHost::cur_insert`]/[`ElispHost::cur_delete`] adjust every live marker.
pub struct MarkerData {
    pub buffer: Option<usize>,
    pub pos: usize,
    pub insertion_type: bool,
}

/// An overlay: a range of buffer positions carrying a property list.
///
/// Like a marker, the data is shared (`Rc`) between the [`Obj::Overlay`] and
/// the owning buffer's `overlays` list, so an edit adjusts both ends through
/// one borrow. The two advance flags are what `make-overlay`'s FRONT-ADVANCE
/// and REAR-ADVANCE control, and they are exactly a marker's insertion type
/// applied to each end: text inserted AT the start goes inside the overlay
/// unless FRONT-ADVANCE, and text inserted at the end goes outside it unless
/// REAR-ADVANCE.
///
/// `buffer` is `None` for a deleted overlay, which is why `overlay-start` and
/// `overlay-buffer` both answer nil after `delete-overlay` while the object
/// itself stays an overlay.
pub struct OverlayData {
    pub buffer: Option<usize>,
    pub start: usize,
    pub end: usize,
    pub front_advance: bool,
    pub rear_advance: bool,
    /// Property list, newest first — the order `overlay-properties` reports.
    pub props: Vec<(Value, Value)>,
}

/// An elisp hash table, in Emacs's slot model (`struct Lisp_Hash_Table`, fns.c).
///
/// Storage is a SLOT VECTOR in allocation order plus a free list, not a packed
/// association vector, because Emacs's slot order is directly observable:
/// `maphash`, the `#s(hash-table …)` printer and `hash-table-keys` all walk
/// slots in index order, and `remhash` frees a slot that the NEXT `puthash`
/// reuses (LIFO). A packed vector answered
///
/// ```text
/// (let ((h (make-hash-table)))
///   (dotimes (i 5) (puthash i i h))
///   (remhash 2 h) (puthash 9 9 h)
///   (let (acc) (maphash (lambda (k _v) (push k acc)) h) (nreverse acc)))
///
///   emacs 30.2   (0 1 9 3 4)      ; 9 took the slot 2 freed
///   packed       (0 1 3 4 9)      ; 9 appended
/// ```
///
/// `index` maps a key hash to the slots holding keys with that hash, which is
/// what makes `gethash`/`puthash` O(1). Before it, every lookup was a linear
/// scan over a freshly CLONED entry vector — O(n) comparisons and one O(n)
/// allocation per operation, so a 20 000-key build-then-read took 30 s.
///
/// The hash is computed once, when the key goes in, exactly as Emacs does. A key
/// mutated after insertion therefore becomes unfindable, which is Emacs's
/// behaviour too (`(puthash k 'v h)` then `(setcar k 2)` then `(gethash k h)`
/// answers nil in both).
#[derive(Clone)]
pub struct ElHashTable {
    /// Comparison test: 0 = `eq`, 1 = `eql`, 2 = `equal`, 3 = a
    /// `define-hash-table-test` test (whose functions are in `user_test`).
    pub test: u8,
    /// `(NAME TESTFN HASHFN)` when `test` is 3.
    ///
    /// The functions are elisp, so every lookup on such a table has to CALL
    /// elisp — which is why `gethash`/`puthash`/`remhash` are dispatched from
    /// [`crate::host::call_function`] rather than run inside a host borrow.
    pub user_test: Option<(Value, Value, Value)>,
    /// Slots in allocation order; `None` is a freed slot.
    pub slots: Vec<Option<(Value, Value)>>,
    /// Freed slot indices, popped LIFO — Emacs's `next_free` chain.
    free: Vec<u32>,
    /// Key hash → the slots whose key hashes to it.
    index: HashMap<u64, Vec<u32>>,
    /// Live entry count, kept incrementally so `hash-table-count` is O(1).
    live: usize,
    /// Whether `index` is populated. A table restored from a serialized image
    /// arrives with its slots but WITHOUT hashes: rebuilding them needs the
    /// host, to resolve the arena handles inside `equal`-test keys, and at
    /// import time the arena is still being filled. The first lookup calls
    /// [`ElHashTable::reindex`] instead.
    indexed: bool,
    /// Emacs's allocation size (`hash-table-size`), grown by the measured Emacs growth series.
    pub size: usize,
    /// The `:weakness` symbol as given. elisprs has no GC that can drop entries,
    /// so this is reported back and nothing more.
    pub weakness: Value,
}

impl ElHashTable {
    pub fn new(test: u8, size: usize, weakness: Value) -> ElHashTable {
        ElHashTable {
            test,
            user_test: None,
            slots: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            live: 0,
            indexed: true,
            size,
            weakness,
        }
    }

    /// Rebuild a table from a serialized image. The index is left empty and
    /// filled by the first lookup (see `needs_index`).
    pub fn from_slots(
        test: u8,
        slots: Vec<Option<(Value, Value)>>,
        free: Vec<u32>,
        size: usize,
        weakness: Value,
    ) -> ElHashTable {
        let live = slots.iter().flatten().count();
        ElHashTable {
            test,
            user_test: None,
            slots,
            free,
            index: HashMap::new(),
            live,
            indexed: false,
            size,
            weakness,
        }
    }

    pub fn needs_index(&self) -> bool {
        !self.indexed
    }

    /// Install the hashes computed by the caller (which has the host the
    /// `equal` test needs), one per live slot in slot order.
    pub fn reindex(&mut self, hashes: &[(u32, u64)]) {
        self.index.clear();
        for &(slot, hk) in hashes {
            self.index.entry(hk).or_default().push(slot);
        }
        self.indexed = true;
    }

    /// The allocation size a full table of `size` grows to. Measured on GNU
    /// Emacs 30.2 by filling tables made with each `:size` and reading
    /// `hash-table-size` back: 0→6, then ×4 with a floor of 24 up to 64, ×2
    /// above it (3→24, 5→24, 6→24, 7→28, 10→40, 24→96, 64→256, 65→130).
    fn grown(size: usize) -> usize {
        match size {
            0 => 6,
            n if n <= 64 => (n * 4).max(24),
            n => n * 2,
        }
    }

    pub fn count(&self) -> usize {
        self.live
    }

    /// Live `(key, value)` pairs in slot order — what `maphash`, the printer and
    /// `hash-table-keys` all walk.
    pub fn pairs(&self) -> impl Iterator<Item = &(Value, Value)> {
        self.slots.iter().flatten()
    }

    /// The slots whose key hashes to `hk`. The caller confirms each with the
    /// table's test; a hash collision is a candidate, not a match.
    pub fn candidates(&self, hk: u64) -> &[u32] {
        self.index.get(&hk).map_or(&[][..], |v| v.as_slice())
    }

    pub fn key_at(&self, slot: u32) -> Option<&Value> {
        self.slots[slot as usize].as_ref().map(|(k, _)| k)
    }

    pub fn value_at(&self, slot: u32) -> Option<&Value> {
        self.slots[slot as usize].as_ref().map(|(_, v)| v)
    }

    pub fn set_value_at(&mut self, slot: u32, val: Value) {
        if let Some(e) = self.slots[slot as usize].as_mut() {
            e.1 = val;
        }
    }

    /// Add a key that is not already present, reusing the most recently freed
    /// slot if there is one.
    pub fn insert(&mut self, hk: u64, key: Value, val: Value) {
        if self.live >= self.size {
            self.size = Self::grown(self.size);
        }
        let slot = match self.free.pop() {
            Some(i) => {
                self.slots[i as usize] = Some((key, val));
                i
            }
            None => {
                self.slots.push(Some((key, val)));
                (self.slots.len() - 1) as u32
            }
        };
        self.index.entry(hk).or_default().push(slot);
        self.live += 1;
    }

    /// Free `slot`, whose key hashed to `hk`.
    pub fn remove(&mut self, hk: u64, slot: u32) {
        if self.slots[slot as usize].take().is_none() {
            return;
        }
        if let Some(bucket) = self.index.get_mut(&hk) {
            bucket.retain(|&i| i != slot);
            if bucket.is_empty() {
                self.index.remove(&hk);
            }
        }
        self.free.push(slot);
        self.live -= 1;
    }

    /// `clrhash`: Emacs drops the whole slot vector, so the next `puthash`
    /// starts again at slot 0 rather than reusing a free list.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.index.clear();
        self.live = 0;
    }
}

/// `chartab_size`: the number of slots of a char-table (depth 0) and of a
/// sub-char-table at depth 1, 2 and 3.
pub(crate) const CT_SIZE: [usize; 4] = [64, 16, 32, 128];
/// `chartab_chars`: how many characters one slot covers at each depth.
pub(crate) const CT_CHARS: [u32; 4] = [65_536, 4_096, 128, 1];

/// One slot of a char-table or sub-char-table: a value, or a deeper table that
/// covers the slot's characters.
#[derive(Clone)]
pub enum CtSlot {
    Val(Value),
    Sub(Box<SubCharTable>),
}

/// Emacs's `struct Lisp_Sub_Char_Table`.
#[derive(Clone)]
pub struct SubCharTable {
    pub depth: u8,
    pub min_char: u32,
    pub contents: Vec<CtSlot>,
}

impl SubCharTable {
    /// `make_sub_char_table`: every slot holds `init`.
    fn new(depth: u8, min_char: u32, init: &Value) -> SubCharTable {
        SubCharTable {
            depth,
            min_char,
            contents: vec![CtSlot::Val(init.clone()); CT_SIZE[depth as usize]],
        }
    }

    fn index(&self, c: u32) -> usize {
        ((c - self.min_char) / CT_CHARS[self.depth as usize]) as usize
    }

    /// `optimize_sub_char_table`: `Some(value)` when every slot, after its own
    /// optimisation, is a plain value SAME as the first.
    fn optimize(&mut self, same: &dyn Fn(&Value, &Value) -> bool) -> Option<Value> {
        for slot in &mut self.contents {
            if let CtSlot::Sub(s) = slot {
                if let Some(v) = s.optimize(same) {
                    *slot = CtSlot::Val(v);
                }
            }
        }
        let CtSlot::Val(first) = &self.contents[0] else {
            return None;
        };
        let all_same = self.contents[1..]
            .iter()
            .all(|slot| matches!(slot, CtSlot::Val(v) if same(v, first)));
        all_same.then(|| first.clone())
    }

    /// `sub_char_table_set`.
    fn set(&mut self, c: u32, val: Value) {
        let i = self.index(c);
        if self.depth == 3 {
            self.contents[i] = CtSlot::Val(val);
            return;
        }
        let depth = self.depth;
        let min = self.min_char + i as u32 * CT_CHARS[depth as usize];
        let slot = &mut self.contents[i];
        if let CtSlot::Val(old) = slot {
            let sub = SubCharTable::new(depth + 1, min, old);
            *slot = CtSlot::Sub(Box::new(sub));
        }
        if let CtSlot::Sub(sub) = slot {
            sub.set(c, val);
        }
    }

    /// `sub_char_table_set_range`.
    fn set_range(&mut self, from: u32, to: u32, val: &Value) {
        let depth = self.depth as usize;
        let block = CT_CHARS[depth];
        let from = from.max(self.min_char);
        let mut i = self.index(from);
        let mut c = self.min_char + block * i as u32;
        while i < CT_SIZE[depth] {
            if c > to {
                break;
            }
            if from <= c && c + block - 1 <= to {
                self.contents[i] = CtSlot::Val(val.clone());
            } else {
                let slot = &mut self.contents[i];
                if let CtSlot::Val(old) = slot {
                    let sub = SubCharTable::new(self.depth + 1, c, old);
                    *slot = CtSlot::Sub(Box::new(sub));
                }
                if let CtSlot::Sub(sub) = slot {
                    sub.set_range(from, to, val);
                }
            }
            i += 1;
            c += block;
        }
    }
}

/// The `ascii` slot of a char-table: Emacs caches the table or value covering
/// the ASCII block, and refreshes it only when an operation touches ASCII.
#[derive(Clone)]
pub enum CtAscii {
    /// A plain value (also a stale one, after a non-ASCII operation).
    Val(Value),
    /// The depth-3 sub-char-table at slot `[0][0][0]` of the tree.
    Tree,
}

/// An Emacs char-table, laid out as `chartab.c` lays it out: 64 top-level slots
/// each covering 65536 characters, refined through sub-char-tables of 16, 32 and
/// 128 slots. The layout is observable — `prin1` prints it, and a range that
/// covers a whole block stores a value where a single character stores a chain
/// of sub-tables — so operations follow the C ones step for step.
///
/// Lookup (`aref`, `char-table-range`) falls back like Emacs's `char_table_ref`:
/// own char value; if nil → `default`; if that is nil and `parent` is a
/// char-table → recurse into the parent.
#[derive(Clone)]
pub struct CharTable {
    pub subtype: Value,
    pub default: Value,
    pub parent: Value,
    pub extra: Vec<Value>,
    pub contents: Vec<CtSlot>,
    pub ascii: CtAscii,
}

/// Shallow `eq`-style equality for coalescing adjacent char-table runs. Mirrors
/// [`ElispHost::values_eq`] but is a free function usable while the arena is
/// mutably borrowed.
fn ct_val_eq(a: &Value, b: &Value) -> bool {
    if !el_truthy(a) && !el_truthy(b) {
        return true;
    }
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits(),
        (Value::Obj(x), Value::Obj(y)) => x == y,
        (Value::Bool(true), Value::Bool(true)) => true,
        _ => false,
    }
}

/// High bit of a print-label key: names the sub-char-table `ascii` shares with
/// the tree of the char-table whose heap id is the low bits.
const CT_ASCII_LABEL: u32 = 0x8000_0000;

impl SubCharTable {
    /// Every plain value stored below this table, in slot order.
    fn leaf_values(&self, out: &mut Vec<Value>) {
        for slot in &self.contents {
            slot.leaf_values(out, false);
        }
    }
}

impl CtSlot {
    /// The values below this slot, depth first. With SKIP_ASCII the depth-3
    /// table at min-char 0 is skipped: it is the one `ascii` already listed.
    fn leaf_values(&self, out: &mut Vec<Value>, skip_ascii: bool) {
        match self {
            CtSlot::Val(v) => out.push(v.clone()),
            CtSlot::Sub(s) => {
                if skip_ascii && s.depth == 3 && s.min_char == 0 {
                    return;
                }
                for slot in &s.contents {
                    slot.leaf_values(out, skip_ascii);
                }
            }
        }
    }
}

impl CharTable {
    /// `Fmake_char_table`: every slot — default, ascii and extras included —
    /// starts as INIT, then the parent is nil.
    pub fn new(subtype: Value, init: Value, n_extra: usize) -> CharTable {
        CharTable {
            subtype,
            default: init.clone(),
            parent: Value::Undef,
            extra: vec![init.clone(); n_extra],
            contents: vec![CtSlot::Val(init.clone()); CT_SIZE[0]],
            ascii: CtAscii::Val(init),
        }
    }

    /// The raw value stored for char `c` in this table alone (no parent/default
    /// fallback).
    pub fn raw_get(&self, c: u32) -> Value {
        let mut slot = &self.contents[(c / CT_CHARS[0]) as usize];
        loop {
            match slot {
                CtSlot::Val(v) => return v.clone(),
                CtSlot::Sub(s) => slot = &s.contents[s.index(c)],
            }
        }
    }

    /// The depth-3 sub-char-table at `[0][0][0]`, when the tree reaches that deep.
    pub fn ascii_table(&self) -> Option<&SubCharTable> {
        let CtSlot::Sub(s1) = &self.contents[0] else {
            return None;
        };
        let CtSlot::Sub(s2) = &s1.contents[0] else {
            return None;
        };
        match &s2.contents[0] {
            CtSlot::Sub(s3) => Some(s3),
            CtSlot::Val(_) => None,
        }
    }

    /// `copy_char_table`: a deep copy, with the cached ASCII slot recomputed.
    pub fn copied(&self) -> CharTable {
        let mut copy = self.clone();
        copy.ascii = copy.derived_ascii();
        copy
    }

    /// A deep copy that keeps the cached ASCII slot as it is.
    pub fn copied_exact(&self) -> CharTable {
        self.clone()
    }

    /// `Foptimize_char_table`: collapse every sub-table whose slots are all
    /// SAME-equal, then refresh the cached ASCII slot.
    pub fn optimize(&mut self, same: &dyn Fn(&Value, &Value) -> bool) {
        for slot in &mut self.contents {
            if let CtSlot::Sub(s) = slot {
                if let Some(v) = s.optimize(same) {
                    *slot = CtSlot::Val(v);
                }
            }
        }
        self.ascii = self.derived_ascii();
    }

    /// `char_table_ascii`: the value or depth-3 table covering the ASCII block,
    /// reduced to `Val` when some level above it is uniform.
    fn derived_ascii(&self) -> CtAscii {
        let CtSlot::Sub(s1) = &self.contents[0] else {
            return CtAscii::Val(match &self.contents[0] {
                CtSlot::Val(v) => v.clone(),
                CtSlot::Sub(_) => Value::Undef,
            });
        };
        match &s1.contents[0] {
            CtSlot::Val(v) => CtAscii::Val(v.clone()),
            CtSlot::Sub(s2) => match &s2.contents[0] {
                CtSlot::Val(v) => CtAscii::Val(v.clone()),
                CtSlot::Sub(_) => CtAscii::Tree,
            },
        }
    }

    /// `char_table_set`.
    pub fn set(&mut self, c: u32, val: Value) {
        let i = (c / CT_CHARS[0]) as usize;
        let slot = &mut self.contents[i];
        if let CtSlot::Val(old) = slot {
            let sub = SubCharTable::new(1, i as u32 * CT_CHARS[0], old);
            *slot = CtSlot::Sub(Box::new(sub));
        }
        if let CtSlot::Sub(sub) = slot {
            sub.set(c, val);
        }
        if c < 128 {
            self.ascii = self.derived_ascii();
        }
    }

    /// `char_table_set_range`: set every char in `from..=to` to `val`.
    pub fn set_range(&mut self, from: u32, to: u32, val: Value) {
        if from == to {
            self.set(from, val);
            return;
        }
        let lim = (to / CT_CHARS[0]) as usize;
        let mut i = (from / CT_CHARS[0]) as usize;
        let mut c = i as u32 * CT_CHARS[0];
        while i <= lim {
            if c > to {
                break;
            }
            if from <= c && c + CT_CHARS[0] - 1 <= to {
                self.contents[i] = CtSlot::Val(val.clone());
            } else {
                let slot = &mut self.contents[i];
                if let CtSlot::Val(old) = slot {
                    let sub = SubCharTable::new(1, c, old);
                    *slot = CtSlot::Sub(Box::new(sub));
                }
                if let CtSlot::Sub(sub) = slot {
                    sub.set_range(from, to, &val);
                }
            }
            i += 1;
            c += CT_CHARS[0];
        }
        if from < 128 {
            self.ascii = self.derived_ascii();
        }
    }

    /// `(set-char-table-range TABLE t VALUE)`: every top-level slot, and the
    /// cached ASCII slot, becomes VALUE.
    pub fn set_all(&mut self, val: Value) {
        for slot in &mut self.contents {
            *slot = CtSlot::Val(val.clone());
        }
        self.ascii = CtAscii::Val(val);
    }

    /// The table as `(start, value)` runs, coalescing neighbours holding the
    /// same value; the first run starts at 0 and the last runs to `MAX_CHAR`.
    pub fn runs(&self) -> Vec<(u32, Value)> {
        fn walk(slots: &[CtSlot], min: u32, block: u32, out: &mut Vec<(u32, Value)>) {
            for (i, slot) in slots.iter().enumerate() {
                let start = min + i as u32 * block;
                match slot {
                    CtSlot::Val(v) => match out.last() {
                        Some((_, last)) if ct_val_eq(last, v) => {}
                        _ => out.push((start, v.clone())),
                    },
                    CtSlot::Sub(s) => {
                        walk(&s.contents, s.min_char, CT_CHARS[s.depth as usize], out)
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.contents, 0, CT_CHARS[0], &mut out);
        out
    }

    /// The tree flattened for the heap image: each top-level slot in order, a
    /// sub-table as a `Sub` marker followed by its own slots, depth first.
    pub fn flatten(&self) -> Vec<CtSer> {
        fn walk(slots: &[CtSlot], out: &mut Vec<CtSer>) {
            for slot in slots {
                match slot {
                    CtSlot::Val(v) => out.push(CtSer::Val(v.clone())),
                    CtSlot::Sub(s) => {
                        out.push(CtSer::Sub);
                        walk(&s.contents, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.contents, &mut out);
        out
    }

    /// Inverse of [`CharTable::flatten`].
    pub fn unflatten(flat: &[CtSer]) -> Vec<CtSlot> {
        fn read(flat: &[CtSer], pos: &mut usize, depth: usize, min: u32) -> Vec<CtSlot> {
            let mut slots = Vec::with_capacity(CT_SIZE[depth]);
            for i in 0..CT_SIZE[depth] {
                let item = flat.get(*pos).cloned().unwrap_or(CtSer::Val(Value::Undef));
                *pos += 1;
                match item {
                    CtSer::Val(v) => slots.push(CtSlot::Val(v)),
                    CtSer::Sub => {
                        let child_min = min + i as u32 * CT_CHARS[depth];
                        let contents = read(flat, pos, depth + 1, child_min);
                        slots.push(CtSlot::Sub(Box::new(SubCharTable {
                            depth: (depth + 1) as u8,
                            min_char: child_min,
                            contents,
                        })));
                    }
                }
            }
            slots
        }
        let mut pos = 0;
        read(flat, &mut pos, 0, 0)
    }
}

/// A char-table slot in a heap image ([`CharTable::flatten`]).
#[derive(Serialize, Deserialize, Clone)]
pub enum CtSer {
    Val(Value),
    Sub,
}

/// Resolution of a function designator to something callable.
pub enum Resolved {
    Subr {
        f: SubrFn,
        min: usize,
        max: Option<usize>,
        name: String,
    },
    Closure {
        params: Rc<Params>,
        body: Rc<Chunk>,
        is_macro: bool,
        env: Lex,
        /// Dynamic-binding function — see [`Obj::Closure::dynamic`].
        dynamic: bool,
        /// The closure object indirection landed on. `funcall_lambda` signals
        /// `(wrong-number-of-arguments FUN NARGS)` with `fun`, the *resolved*
        /// function — never the symbol the caller wrote — so a wrong-arity call
        /// to a `defun` names `#[(a) (a) (t)]`, not `f1`. (A subr is the other
        /// way round: `eval_sub` signals with `original_fun`, the symbol.)
        object: Value,
    },
}

/// What a designator's function cell names *right now*, for the pre-argument
/// arity guard. Deliberately cheaper than [`ElispHost::resolve_function`]: it
/// clones no closure body, parameter list or captured environment, because on
/// the shape it exists to wave through it must cost as little as possible.
pub enum FnKind {
    /// A subr, with its `(min, max)` arity (`max: None` is Emacs's `MANY`).
    Subr(usize, Option<usize>),
    /// A closure, a macro, or any other callable object.
    Other,
    /// Nothing callable: no function cell, or an alias chain that dead-ends.
    Vacant,
}

impl FnKind {
    /// Whether Emacs rejects a call of `argc` arguments *before* evaluating any
    /// of them. Only a subr's arity is checked that early: `eval_sub` reads
    /// `XSUBR (fun)->max_args` and signals straight from the argument-count
    /// switch, while a closure reaches `funcall_lambda` only after its arguments
    /// have already been evaluated into a vector.
    pub fn rejects_before_args(&self, argc: usize) -> bool {
        match self {
            FnKind::Subr(min, max) => argc < *min || max.is_some_and(|m| argc > m),
            _ => false,
        }
    }
}

/// Prelude functions whose Emacs counterpart is a C subr, so a wrong-arity call
/// names the callee as written (`(wrong-number-of-arguments cl-first 2)`) instead
/// of the `(MANDATORY . NONREST)` template every other preloaded function reports
/// (see [`ElispHost::signal_closure_wrong_nargs`]). A name belongs here iff
/// `(subrp (symbol-function NAME))` is non-nil in Emacs while the prelude defines
/// NAME as Lisp; sorted, because it is binary-searched.
const PRELUDE_C_SUBR_NAMES: &[&str] = &[
    "/=",
    "all-completions",
    "arrayp",
    "assoc-string",
    "autoload",
    "backward-prefix-chars",
    "bare-symbol",
    "barf-if-buffer-read-only",
    "base64-decode-region",
    "base64-encode-region",
    "base64url-encode-region",
    "bindings--define-key",
    "buffer-enable-undo",
    "buffer-file-name",
    "buffer-hash",
    "byte-code-function-p",
    "capitalize",
    "capitalize-region",
    "capitalize-word",
    "car-safe",
    "cdr-safe",
    "char-syntax",
    "characterp",
    "check-coding-system",
    "cl-first",
    "cl-rest",
    "cl-type-of",
    "cl-values",
    "coding-system-aliases",
    "coding-system-base",
    "coding-system-eol-type",
    "coding-system-p",
    "coding-system-plist",
    "command-remapping",
    "commandp",
    "compare-buffer-substrings",
    "copy-alist",
    "copy-sequence",
    "copy-syntax-table",
    "current-message",
    "current-time-zone",
    "decode-coding-region",
    "defalias",
    "define-hash-table-test",
    "define-key",
    "delete",
    "delq",
    "detect-coding-region",
    "detect-coding-string",
    "directory-files",
    "documentation",
    "documentation-property",
    "documentation-stringp",
    "downcase-region",
    "downcase-word",
    "encode-coding-region",
    "equal-including-properties",
    "error-message-string",
    "featurep",
    "find-operation-coding-system",
    "following-char",
    "force-mode-line-update",
    "format-message",
    "forward-comment",
    "get",
    "get-char-property",
    "get-load-suffixes",
    "hash-table-rehash-size",
    "hash-table-rehash-threshold",
    "insert-and-inherit",
    "insert-before-markers",
    "insert-byte",
    "insert-file-contents",
    "integer-or-marker-p",
    "interactive-form",
    "internal--define-uninitialized-variable",
    "key-description",
    "keymap-parent",
    "keymapp",
    "kill-all-local-variables",
    "length<",
    "length=",
    "length>",
    "locale-info",
    "locate-file-internal",
    "lookup-key",
    "make-char-table",
    "make-sparse-keymap",
    "make-temp-name",
    "mapcan",
    "matching-paren",
    "modify-syntax-entry",
    "nconc",
    "next-property-change",
    "next-single-property-change",
    "ngettext",
    "nreverse",
    "ntake",
    "number-or-marker-p",
    "overlay-recenter",
    "parse-partial-sexp",
    "plist-get",
    "plist-member",
    "plist-put",
    "preceding-char",
    "prefix-numeric-value",
    "previous-single-property-change",
    "proper-list-p",
    "provide",
    "purecopy",
    "put",
    "remove-list-of-text-properties",
    "require",
    "run-hook-with-args",
    "run-hook-with-args-until-failure",
    "run-hook-with-args-until-success",
    "run-hook-wrapped",
    "run-hooks",
    "safe-length",
    "scan-lists",
    "scan-sexps",
    "sequencep",
    "set-default-toplevel-value",
    "set-keymap-parent",
    "set-syntax-table",
    "set-visited-file-modtime",
    "setplist",
    "single-key-description",
    "skip-syntax-backward",
    "skip-syntax-forward",
    "standard-syntax-table",
    "string-collate-equalp",
    "string-collate-lessp",
    "string-equal",
    "string-lessp",
    "string-reverse",
    "string-to-syntax",
    "string-version-lessp",
    "string-width",
    "string<",
    "string=",
    "substitute-in-file-name",
    "symbol-plist",
    "symbol-with-pos-p",
    "syntax-class-to-char",
    "syntax-table",
    "syntax-table-p",
    "take",
    "test-completion",
    "text-property-any",
    "text-property-not-all",
    "text-quoting-style",
    "time-add",
    "time-convert",
    "time-equal-p",
    "time-less-p",
    "time-subtract",
    "try-completion",
    "unencodable-char-position",
    "upcase-initials",
    "upcase-initials-region",
    "upcase-region",
    "upcase-word",
    "value<",
    "verify-visited-file-modtime",
    "visited-file-modtime",
    "wholenump",
    "write-region",
];

/// Emacs's `exec_byte_code` arity template — `(MANDATORY, NONREST)` — for every
/// function elisprs implements as a Rust subr while Emacs implements it in
/// *byte-compiled Lisp*.
///
/// The two differ only in what a wrong-arity call reports, and only because
/// elisprs moved the implementation into Rust. Emacs reaches these through
/// `exec_byte_code`, which signals `(wrong-number-of-arguments (MANDATORY .
/// NONREST) NARGS)`; a Rust subr would otherwise report the callee, so
/// `(split-string)` answered `(wrong-number-of-arguments split-string 0)` where
/// Emacs answers `(wrong-number-of-arguments (1 . 4) 0)`. Every entry in the
/// list was measured, not inferred: it is `(logand ARGLIST 127)` and `(ash
/// ARGLIST -8)` read off the compiled object's own arglist word under the pinned
/// oracle. NONREST is NOT `func-arity`'s cdr — `error` is `(1 . many)` by
/// `func-arity` and `(1 . 1)` here, because NONREST counts formals before
/// `&rest`.
///
/// A name belongs here if and only if `(subrp (symbol-function NAME))` is nil in
/// Emacs and non-nil in elisprs. Porting one of these into the prelude as real
/// Lisp removes its entry; adding a new Rust subr that shadows a Lisp function
/// adds one.
const LISP_LEVEL_ARITY: &[(&str, u16, u16)] = &[
    ("backward-word", 0, 1),
    ("bignump", 1, 1),
    ("caaaar", 1, 1),
    ("caaadr", 1, 1),
    ("caaar", 1, 1),
    ("caadar", 1, 1),
    ("caaddr", 1, 1),
    ("caadr", 1, 1),
    ("caar", 1, 1),
    ("cadaar", 1, 1),
    ("cadadr", 1, 1),
    ("cadar", 1, 1),
    ("caddar", 1, 1),
    ("cadddr", 1, 1),
    ("caddr", 1, 1),
    ("cadr", 1, 1),
    ("cdaaar", 1, 1),
    ("cdaadr", 1, 1),
    ("cdaar", 1, 1),
    ("cdadar", 1, 1),
    ("cdaddr", 1, 1),
    ("cdadr", 1, 1),
    ("cdar", 1, 1),
    ("cddaar", 1, 1),
    ("cddadr", 1, 1),
    ("cddar", 1, 1),
    ("cdddar", 1, 1),
    ("cddddr", 1, 1),
    ("cdddr", 1, 1),
    ("cddr", 1, 1),
    ("char-uppercase-p", 1, 1),
    ("count-lines", 2, 3),
    ("error", 1, 1),
    ("fixnump", 1, 1),
    ("generate-new-buffer", 1, 2),
    ("hash-table-keys", 1, 1),
    ("hash-table-values", 1, 1),
    ("looking-at-p", 1, 1),
    ("lsh", 2, 2),
    ("macroexpand-1", 1, 2),
    ("macroexpand-all", 1, 2),
    ("macrop", 1, 1),
    ("match-string", 1, 2),
    ("member-ignore-case", 2, 2),
    ("oclosure--copy", 2, 2),
    ("oclosure--fix-type", 2, 2),
    ("oclosure--get", 3, 3),
    ("oclosure--set", 3, 3),
    ("oclosure-type", 1, 1),
    ("sha1", 1, 4),
    ("shell-command-to-string", 1, 1),
    ("special-form-p", 1, 1),
    ("split-string", 1, 4),
    ("store-substring", 3, 3),
    ("string-empty-p", 1, 1),
    ("string-join", 1, 2),
    ("string-match-p", 2, 3),
    ("string-prefix-p", 2, 3),
    ("string-suffix-p", 2, 3),
    ("string-to-list", 1, 1),
    ("string-to-vector", 1, 1),
    ("url-hexify-string", 1, 2),
    ("url-unhex-string", 1, 2),
    ("user-error", 1, 1),
];

/// The `(MANDATORY, NONREST)` template for a subr Emacs implements in
/// byte-compiled Lisp. See [`LISP_LEVEL_ARITY`].
fn lisp_level_arity(name: &str) -> Option<(u16, u16)> {
    LISP_LEVEL_ARITY
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, m, r)| (*m, *r))
}

/// print.c `PRINT_CIRCLE`: the max print nesting depth. With `print-circle`
/// nil, an object nested this deep signals "Apparently circular structure being
/// printed" instead of printing (Emacs errors at exactly this depth).
const PRINT_CIRCLE: usize = 200;

/// The standard input `read-from-minibuffer` reads in batch: the process
/// stdin for the `elisp` binary, or a fixed buffer an embedder feeds in.
#[derive(Clone)]
pub enum StdinSource {
    Process,
    Fed(std::io::Cursor<Vec<u8>>),
}

impl std::io::Read for StdinSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            StdinSource::Process => std::io::stdin().read(buf),
            StdinSource::Fed(c) => c.read(buf),
        }
    }
}

#[derive(Clone)]
pub struct ElispHost {
    pub(crate) arena: Arena,
    /// The windows, frames and window configurations of [`crate::window`],
    /// the selected ones, and window.c's counters.
    pub(crate) windows: Vec<crate::window::WindowData>,
    pub(crate) frames: Vec<crate::window::FrameData>,
    pub(crate) window_configs: Vec<crate::window::WindowConfig>,
    pub(crate) selected_window: usize,
    pub(crate) selected_frame: usize,
    pub(crate) window_count: i64,
    pub(crate) window_select_count: i64,
    /// The next buffer-list order key (`EditBuffer::list_order`).
    pub(crate) buffer_order_seq: i64,
    /// `b->last_window_start`: where each buffer's window started when a window
    /// last stopped showing it.
    pub(crate) last_window_start: HashMap<usize, usize>,
    /// undo.c `point_before_last_command_or_undo` and
    /// `buffer_before_last_command_or_undo`: set by `undo-boundary` (there is
    /// no command loop), read by `record_point`.
    point_before_last_command_or_undo: Option<usize>,
    buffer_before_last_command_or_undo: Option<usize>,
    obarray: HashMap<String, u32>,
    /// Arena length right after `install` (the builtin objects). Everything at or
    /// above this index is user/prelude data — the portion serialized for AOT.
    builtin_count: usize,
    /// Arena length right after the prelude loaded (0 before). A closure below
    /// this line models Emacs's preloaded, byte-compiled Lisp, whose arity
    /// errors name the `(MANDATORY . NONREST)` template rather than the function.
    prelude_end: usize,
    /// Dynamic-binding save stack. Each `let`/param binding of a special variable
    /// pushes one entry; `unbind_to` pops and restores.
    specstack: Vec<SpecEntry>,
    /// Current lexical environment (the chain of `let`/closure frames).
    lex: Lex,
    /// Whether the code now running was evaluated with `lexical-binding` nil.
    /// Emacs picks the binding mode per *evaluated form* — `eval`'s LEXICAL
    /// argument, or the file-local variable a file was loaded with — so this is a
    /// dynamic-extent flag, saved and restored around `eval` and around every call
    /// into a closure that remembers the mode it was made in.
    ///
    /// While set: `let`/`let*`/parameter bindings all go on the specstack (every
    /// symbol behaves as if `defvar`'d), and a `lambda` captures nothing. Default
    /// `false` — elisprs's own prelude and every file it loads are lexical.
    pub(crate) dynamic_binding: bool,
    /// Elisp call depth (`run_closure` nesting), bounded by `max-lisp-eval-depth`.
    pub(crate) eval_depth: usize,
    /// The `eval_depth` of each frame `funcall-interactively` is running, which
    /// `called-interactively-p` compares its caller's frame with.
    pub(crate) interactive_depths: Vec<usize>,
    /// Arena handle of `max-lisp-eval-depth`, resolved once on first use so the
    /// per-call limit check is an array index rather than an obarray lookup.
    max_depth_sym: Option<u32>,
    /// `(macro . FUNCTION)` stand-ins for the macros the compiler lowers as
    /// intrinsics — see [`ElispHost::introspect_function_cell`].
    intrinsic_macro_cells: HashMap<u32, Value>,
    /// Whether the code now running is *compiling* rather than executing: set
    /// around the macro-expand + lower half of each top-level form. See
    /// [`Self::compile_interned`].
    compiling_form: bool,
    /// Symbols the COMPILER interned, as opposed to symbols the running program
    /// interned. A cached heap image has to tell them apart, because it re-claims
    /// the global obarray name of every symbol it carries: a symbol a run created
    /// with `(intern "x")` was baked into the image and re-interned on every
    /// later hit of the same script, so the script answered differently on a warm
    /// cache than on a cold one — with input it had never seen:
    ///
    /// ```text
    ///   FUZZ_CORPUS=interns-zqleak.el elisp drive.el   # writes the cache
    ///   FUZZ_CORPUS=asks-only.el      elisp drive.el   # warm: =zqleak
    ///   FUZZ_CORPUS=asks-only.el      elisp drive.el   # cold: =nil  (and Emacs: nil)
    /// ```
    ///
    /// A symbol the compiler interned is different: it is a literal of the file,
    /// the chunk references its handle, and a hit does not compile — so the image
    /// must carry it interned or the replay resolves a name to nothing.
    compile_interned: HashSet<u32>,
    /// Per-scope unwind info: (saved lexical env, specstack depth at entry).
    frame_stack: Vec<(Lex, usize)>,
    pub(crate) error: Option<String>,
    /// A pending `throw`: (tag, value). Set by `throw`, consumed by `catch`.
    /// Distinguishes a non-local `throw` from an ordinary error during unwinding.
    pub(crate) pending_throw: Option<(Value, Value)>,
    /// Tags of the `catch` frames currently active, so `throw` can detect when no
    /// matching catch exists and signal `no-catch` (like Emacs) instead of leaking.
    pub(crate) catch_tags: Vec<Value>,
    /// Active `handler-bind` and `condition-case` handlers, innermost last; see
    /// [`run_signal_handlers`]. `condition-case` only registers itself while a
    /// `handler-bind` is active, since nothing else reads the stack.
    pub(crate) handlers: Vec<HandlerFrame>,
    /// The error whose `handler-bind` handlers have run already, so that the
    /// frames it unwinds through do not run them again.
    pub(crate) signaled: Option<String>,
    /// The structured error object `(ERROR-SYMBOL . DATA)` from the most recent
    /// `signal`/`error`, so `condition-case` can bind the handler variable to the
    /// real list (not a re-parsed string). Cleared when entering a c-c body.
    pub(crate) pending_error: Option<(String, Value)>,
    /// Regexp match data from the last successful `string-match`: the subject
    /// string plus char-position spans for the whole match (group 0) and each
    /// capture group. `match-beginning`/`match-end`/`match-string` read it.
    pub(crate) match_data: Option<MatchData>,
    /// print.c `printchar_stdout_last`: the last character written to stdout,
    /// which is what `(terpri t t)` consults in batch. NUL before any output.
    pub(crate) stdout_last: char,
    /// In-process stdout sink. When `Some`, everything the program writes to
    /// stdout is appended here instead of reaching the process; an embedder
    /// ([`crate::embed::run_program`]) turns it on. `None` is the `elisp` binary.
    pub capture: Option<String>,
    /// Where `read-from-minibuffer` / `read-string` read their line from in
    /// batch; see [`StdinSource`].
    pub stdin: StdinSource,
    /// Set by `print_inner` when nesting reaches `PRINT_CIRCLE`; the print entry
    /// points (`prin1`/`print`/`princ`/`format`) read it to signal Emacs's
    /// `error "Apparently circular structure being printed"`. `Cell` so the
    /// `&self` printer can record it. Reset at the top of every `print` call.
    pub(crate) print_overflow: Cell<bool>,
    /// print.c `new_backquote_output`: how many enclosing `` (\` X) `` forms the
    /// printer is inside, which is what lets `(\, X)` print as `,X`.
    pub(crate) print_backquote_depth: Cell<u32>,
    /// `print-circle` label table for ONE print call: arena id → print.c's status
    /// field, using the same encoding `Vprint_number_table` does. `0` is `Qt`
    /// ("candidate, seen once, no label"); `-N` is "label N assigned by
    /// [`ElispHost::print_preprocess`], not yet printed"; `N` is "already printed
    /// as `#N=`, so print `#N#`". Populated before printing when `print-circle` is
    /// non-nil, empty otherwise. `RefCell` because the printer runs on `&self`.
    pub(crate) print_labels: RefCell<HashMap<u32, i64>>,
    /// print.c `print_number_index`: the next unused `#N=` label. Assigned during
    /// [`ElispHost::print_preprocess`], not while printing.
    pub(crate) print_next_label: Cell<usize>,
    /// print.c `being_printed[PRINT_CIRCLE]`: the chain of objects currently open,
    /// indexed by print nesting depth. With `print-circle` nil, print.c scans
    /// `being_printed[0 .. print_depth)` for `BASE_EQ (obj, …)` and emits `#I`
    /// instead of recursing — that is how a self-referencing *car* (or vector,
    /// record or hash-table slot) terminates: `(let ((x (list 1))) (setcar x x) x)`
    /// prints `(#0)`. Only an aggregate can occupy an index below the current
    /// depth (print.c writes a scalar's slot and decrements `print_depth` again
    /// immediately), and every elisprs aggregate is a `Value::Obj`, so the slot
    /// holds an arena id and `None` stands for "not a heap object" — comparing ids
    /// is `BASE_EQ` restricted to the cases that can ever match.
    pub(crate) print_being: RefCell<Vec<Option<u32>>>,
    /// `Vprint_circle` sampled once at the top of a `print` call. print.c re-reads
    /// the global at every object; caching it keeps the per-object cost to a `Cell`
    /// read while preserving the branch it selects — the `being_printed` scan *and*
    /// the `PRINT_CIRCLE` depth ceiling live inside `if (NILP (Vprint_circle))`, so
    /// with the label table on a 250-deep nest prints instead of signalling.
    pub(crate) print_circle_on: Cell<bool>,
    /// `Vprint_gensym` sampled once at the top of a `print` call: an uninterned
    /// symbol prints with a `#:` prefix and, under `print-circle`, becomes a
    /// label candidate (print.c `PRINT_CIRCLE_CANDIDATE_P`).
    pub(crate) print_gensym_on: Cell<bool>,
    /// The global buffer registry. Index 0 is the default buffer (`*scratch*`).
    /// Slots are never removed — `kill-buffer` marks a buffer dead (`name: None`)
    /// so its index (and any live buffer object referencing it) stays valid.
    pub(crate) buffers: Vec<EditBuffer>,
    /// buffer.c's always-local per-buffer slots (`buffer_local_flags` of -1 in
    /// `init_buffer_once`): every buffer has its own value from birth, so
    /// `local-variable-p` is t in a fresh buffer and `kill-local-variable` leaves
    /// them alone. Each entry is the symbol and the value a new buffer starts with.
    pub(crate) always_local: Vec<(u32, SlotInit)>,
    /// Index into `buffers` of the current buffer (`current-buffer`/`set-buffer`).
    pub(crate) current: usize,
    /// xdisp.c `noninteractive_need_newline`: stdout has been written since the
    /// last `message`, so the next one owes stderr a leading newline. See
    /// [`ElispHost::emit`] and the `message` builtin.
    pub(crate) need_newline: bool,
    /// Index into `buffers` of the reserved ` *load*` slot — the buffer `load`
    /// reads the top-level script through (see [`ElispHost::open_load_buffer`]).
    /// Dead until a file is loaded, so `elisp -e` (which models `emacs --eval`)
    /// still reports only the three startup buffers.
    pub(crate) load_buf: usize,
    /// Text properties for strings. `Value::Str` is an `Arc<String>` value with no
    /// room for interval storage, so a propertized string's per-char plists live in
    /// this side table keyed by the `Arc`'s pointer identity. The stored `Weak`
    /// guards against pointer reuse: a lookup only trusts the entry when the weak
    /// still upgrades to the same allocation (a freed-then-reused address fails to
    /// upgrade → treated as unpropertized). Properties therefore travel with cheap
    /// `Arc` clones (`eq` strings) exactly like Emacs, but are lost across `concat`/
    /// `substring` (which mint fresh allocations) unless re-registered explicitly.
    pub(crate) string_props: HashMap<usize, StrProps>,
    /// Free-variable sets per closure TEMPLATE handle — the analysis
    /// [`Self::trim_lex`] runs, memoized so a `lambda` evaluated in a loop pays
    /// for it once. Derived from the template's source, so it is never
    /// serialized: a cache hit recomputes it on the first instantiation.
    pub(crate) closure_free: HashMap<u32, Rc<std::collections::HashSet<u32>>>,
    /// The `eval` walk's expanded `(lambda ...)` forms (by cons handle) and
    /// the body each had as written; the compiler moves it into the
    /// template's [`ClosureSrc::raw_body`] when it lowers that form.
    pub(crate) eval_lambda_raw: HashMap<u32, Vec<Value>>,
    /// `(defun|defmacro NAME ARGLIST . BODY)` forms with a `declare` that were
    /// expanded before the prelude defined the declaration bridge; the prelude
    /// replays their declarations once it exists (`--early-declarations--`).
    pub(crate) early_declarations: Vec<Value>,
    /// The interactive specs of the primitives that are commands (the
    /// `intspec` of a C `DEFUN`), keyed by the subr object's handle.
    pub(crate) subr_intspecs: HashMap<u32, Value>,
    /// Symbols a `compiler-macro` property has been put on.
    ///
    /// [`macroexpand_all`] has to ask whether a call's head has one, and the
    /// property lives in an elisp plist — so asking costs an elisp call, on
    /// every call form in every file. This set is the cheap pre-filter: the one
    /// place the property is written (`function-put`, prelude) records the
    /// handle here, so the elisp lookup only happens for a head that really has
    /// one. Derived state, never serialized; the prelude re-registers on a cold
    /// run and a warm one inherits the compiled expansions already made.
    pub(crate) compiler_macros: std::collections::HashSet<u32>,
    /// The one shared empty string object. Emacs allocates `empty_unibyte_string`
    /// once (alloc.c) and every zero-length string IS that object, so
    /// `(eq "" (make-string 0 ?a))` is `t`. Allocated in the built-in arena
    /// prefix, so the handle is identical on the cache-hit and cache-miss paths
    /// and is never serialized as user heap. Nothing can mutate it: `aset` on a
    /// zero-length string is `args-out-of-range` and `clear-string` is a no-op.
    pub(crate) empty_string: Value,
    /// The one shared empty vector. alloc.c `zero_vector` is allocated once and
    /// every zero-length vector IS that object, so `(eq (vector) [])` is `t`.
    /// Same placement and immutability argument as `empty_string`: `aset` on it
    /// is `args-out-of-range` and `fillarray` touches nothing.
    pub(crate) empty_vector: Value,
    /// OClosure metadata, keyed by the closure object's arena handle. An OClosure
    /// (`oclosure.el`) is an ordinary [`Obj::Closure`] that also carries a *type*
    /// symbol and an ordered list of *slot* symbol handles. The slot *values* are
    /// not stored here — they live in the closure's captured lexical env (the same
    /// storage the closure body reads), so `oclosure--set` and a body `setq` stay
    /// mutually visible, exactly as Emacs stores oclosure slots in the closure's
    /// env alist. This side table (rather than a field on `Obj::Closure`) keeps the
    /// compiler's closure-template construction untouched. Session-local: not part
    /// of the AOT heap image (oclosure-heavy libraries load at runtime).
    pub(crate) oclosure_meta: HashMap<u32, OClosureMeta>,
    /// Registered AOP pattern-intercepts (elisprs extension, ported from zshrs's
    /// `src/extensions/intercepts.rs`). This is the GLOB/pattern-matching advice
    /// layer — distinct from elisp's per-symbol nadvice (`advice-add`): one
    /// registration fires across every symbol whose name matches a glob such as
    /// `"forward-*"`, `"_*"`, or `"all"`, with before/after/around timing and a
    /// `proceed` protocol. Fired from [`call_function`]. Runtime-only (never
    /// serialized). See [`crate::intercepts`].
    pub(crate) intercepts: Vec<crate::intercepts::Intercept>,
    /// Symbols that elisp-level `fset`/`defalias` has pointed at a **subr**.
    ///
    /// Such a symbol has shown it can change what kind of function it names, so
    /// a later call to it gets the pre-argument arity guard even when the cell
    /// live at compile time would accept the count: the next `fset` can retarget
    /// it at a narrower subr before the call runs, and Emacs checks the cell
    /// that is live at the call. Only the `fset` subr records here — `defun`
    /// lowers to the `FSET` op and `defsubr` installs the builtins, so neither
    /// puts an ordinary definition in this set. Runtime-only (never serialized).
    pub(crate) subr_aliased: std::collections::HashSet<u32>,
    /// Re-entrancy guard for the intercept layer: set while an advice body (or a
    /// proceeded original) runs so nested function calls dispatch normally instead
    /// of re-triggering intercepts (prevents infinite recursion when advice calls
    /// a function its own pattern matches).
    pub(crate) intercept_active: bool,
    /// The callee + argument values of the function currently under an `around`
    /// intercept, so `(intercept-proceed)` can run the original. `None` outside an
    /// active around advice.
    pub(crate) intercept_current: Option<(Value, Vec<Value>)>,
    /// Set by `(intercept-proceed)` — records that an around advice ran the
    /// original command (mirrors zshrs's `__intercept_proceed` flag).
    pub(crate) intercept_proceeded: bool,
    /// Source line (1-based) of each list form, keyed by the head cons's arena
    /// handle. Populated by the reader; read by the compiler in debug mode to
    /// emit the DAP statement markers that drive line-level breakpoints/stepping.
    /// Session-local (never serialized); a fresh `reset_host` clears it.
    pub(crate) form_lines: HashMap<u32, u32>,
}

/// What [`ElispHost::closure_parts`] reports: `(is_macro, dynamic, arglist,
/// body, captures)`, where `captures` is the lexical chain innermost-first as
/// `(symbol-handle, value)`, a local special declaration's value being None.
/// This is exactly the `#[ARGLIST BODY ENV]` structure Emacs's `equal` walks
/// for an interpreted closure.
pub type ClosureParts = (bool, bool, Value, Vec<Value>, Vec<(u32, Option<Value>)>);

/// A closure's printable source: the arglist as written and the body forms.
#[derive(Default)]
pub struct ClosureSrc {
    pub arglist: Value,
    pub body: Vec<Value>,
    /// For a `lambda` reached by the `eval` walk: its body as written, before
    /// any expansion. eval.c `Ffunction` hands that unexpanded body to
    /// `cconv-make-interpreted-closure`, which keeps it when no lexical
    /// variable is in scope and otherwise replaces it by its `macroexpand-all`
    /// — see `eval_closure_source`.
    pub raw_body: Option<Vec<Value>>,
}

/// A closure's source body split the way eval.c `Ffunction` splits a lambda
/// before `make-interpreted-closure` stores it: a leading string is the
/// docstring unless it is the only form, an `(interactive ...)` form after
/// that is the interactive spec, and an empty remainder becomes `(nil)`.
pub struct ClosureSlots {
    pub body: Vec<Value>,
    pub doc: Option<Value>,
    pub iform: Option<Value>,
}

impl ClosureSrc {
    pub fn slots(&self, h: &ElispHost) -> ClosureSlots {
        let mut body: &[Value] = &self.body;
        let mut doc = None;
        if body.len() > 1 && h.is_string(&body[0]) {
            doc = Some(body[0].clone());
            body = &body[1..];
        }
        let mut iform = None;
        if let Some(first) = body.first() {
            let is_interactive = match h.obj(first) {
                Some(Obj::Cons(head, _)) => h.sym_name(head).as_deref() == Some("interactive"),
                _ => false,
            };
            if is_interactive {
                iform = Some(first.clone());
                body = &body[1..];
            }
        }
        let body = if body.is_empty() {
            vec![Value::Undef]
        } else {
            body.to_vec()
        };
        ClosureSlots { body, doc, iform }
    }
}

/// The cells of a symbol that the *running* file may mutate, snapshotted before
/// it runs so a cached heap image can roll them back (the cached chunks replay
/// every one of them on a hit). `special` is absent: `install` sets it for the
/// builtins, and a file's own is replayed with its forms (`crate::effects`).
/// The prelude-built per-buffer state a cache hit has to restore; see
/// [`ElispHost::export_buffer_state`].
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct BufferState {
    pub always_local: Vec<(u32, SlotInit)>,
    /// One entry per buffer slot, by index: `(variable handle, binding)`.
    pub locals: Vec<Vec<(u32, Option<Value>)>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SymbolBaseline {
    pub value: Option<Value>,
    pub function: Option<Value>,
    pub buffer_local_auto: bool,
    pub alias_of: Option<u32>,
}

/// The state outside the arena that [`ElispHost::end_expansion`] compares.
pub(crate) struct ExpansionStart {
    match_data: Option<MatchData>,
    current: usize,
    buffers: Vec<BufferMark>,
}

/// What identifies a buffer's contents and position, and its local bindings.
#[derive(PartialEq)]
struct BufferPosition {
    name: Option<String>,
    modiff: i64,
    point: usize,
    begv: usize,
    zv: usize,
}

struct BufferMark {
    position: BufferPosition,
    locals: IndexMap<u32, Option<Value>>,
}

impl BufferPosition {
    fn of(b: &EditBuffer) -> BufferPosition {
        BufferPosition {
            name: b.name.clone(),
            modiff: b.mods.modiff,
            point: b.point,
            begv: b.begv,
            zv: b.zv,
        }
    }
}

impl BufferMark {
    fn of(b: &EditBuffer) -> BufferMark {
        BufferMark {
            position: BufferPosition::of(b),
            locals: b.locals.clone(),
        }
    }

    fn matches(&self, b: &EditBuffer) -> bool {
        self.position == BufferPosition::of(b)
            && self.locals.len() == b.locals.len()
            && self
                .locals
                .iter()
                .all(|(id, old)| b.locals.get(id).is_some_and(|new| same_cell(old, new)))
    }
}

/// Type + slot layout attached to an [`Obj::Closure`] to make it an OClosure.
/// `ty` is the type symbol's handle; `slots` are the slot symbols' handles in
/// declaration order (index 0 = first slot). Values live in the closure's env.
#[derive(Clone)]
pub struct OClosureMeta {
    pub ty: u32,
    pub slots: Vec<u32>,
}

/// A string's text-property entry: the weak handle guarding against a reused
/// pointer, one plist per character, and the recorded interval boundaries.
pub(crate) type StrProps = (Weak<String>, Vec<Value>, Vec<u32>);

/// An editing buffer: a char vector, a 1-based point, narrowing bounds, the mark,
/// plus the buffer-local variable slots and the local keymap slot. Positions are
/// 1-based (`point-min` = `begv`, `point-max` = `zv`). `begv`/`zv`/`mark`/the
/// save stacks track edits with Emacs marker semantics (see
/// [`ElispHost::cur_insert`]/[`ElispHost::cur_delete`]).
#[derive(Default, Clone)]
pub struct EditBuffer {
    /// The buffer's name, or `None` once killed (the slot is retained so existing
    /// buffer objects keep resolving; `buffer-live-p` reads this).
    pub name: Option<String>,
    /// `inhibit_buffer_hooks`: made with INHIBIT-BUFFER-HOOKS, so killing it
    /// runs neither `kill-buffer-query-functions` nor `kill-buffer-hook`.
    pub inhibit_hooks: bool,
    /// This buffer's own `Obj::Buffer` handle, allocated once so buffer objects
    /// are `eq`-stable. `Value::Undef` only during initial construction.
    pub self_obj: Value,
    /// `enable-multibyte-characters`. The text of a unibyte buffer is bytes.
    pub multibyte: bool,
    pub text: Vec<char>,
    /// Text-property plists, one per character (parallel to `text`, same length).
    /// Each entry is a plist `Value` (`Value::Undef` = no properties). Kept in sync
    /// with every `cur_insert`/`cur_delete` (inserted chars get nil props — plain
    /// `insert` does not inherit, matching Emacs).
    pub props: Vec<Value>,
    /// Recorded interval boundaries of `props` (0-based char indices; see
    /// [`crate::textprop`]).
    pub prop_bounds: Vec<u32>,
    /// Live markers pointing into this buffer, adjusted on every edit. Shared
    /// (`Rc`) with the corresponding `Obj::Marker`; a marker is removed here when
    /// it is re-pointed (`set-marker`) elsewhere or detached.
    pub markers: Vec<Rc<RefCell<MarkerData>>>,
    /// Overlays in this buffer, in creation order — which is the order
    /// `overlays-in` reports them in.
    pub overlays: Vec<Rc<RefCell<OverlayData>>>,
    /// Point: 1-based, always kept within `[begv, zv]`.
    pub point: usize,
    /// Narrowing lower bound (`point-min`); 1 when un-narrowed. Marker-like with
    /// insertion-type nil.
    pub begv: usize,
    /// Narrowing upper bound (`point-max`); `text.len()+1` when un-narrowed.
    /// Marker-like with insertion-type t (text inserted at `zv` extends the region).
    pub zv: usize,
    /// The buffer's mark marker (`BVAR (b, mark)`), allocated on first use;
    /// `Value::Undef` until then. It is an ordinary marker in `markers`, so
    /// edits adjust it like any other.
    pub mark: Value,
    /// `save-excursion` point markers (insertion-type nil), a per-buffer LIFO
    /// stack: unwind-protect guarantees strict nesting, so the top entry is always
    /// the matching one.
    pub se_markers: Vec<usize>,
    /// `save-restriction` saved `(begv, zv)` pairs, adjusted for edits inside the
    /// body so the restored restriction tracks intervening insertions/deletions.
    pub restrict_stack: Vec<(usize, usize)>,
    /// Buffer-local variable bindings. `Some(v)` is a bound local; `None` is a
    /// *void* local (created by `make-local-variable` on a void variable — reading
    /// it still signals `void-variable`, but `local-variable-p` is non-nil). Key
    /// absence means the variable is not local in this buffer.
    pub locals: IndexMap<u32, Option<Value>>,
    /// The buffer's local keymap slot (`use-local-map`/`current-local-map`).
    pub local_map: Value,
    /// `MODIFF`, `CHARS_MODIFF`, `SAVE_MODIFF` and `AUTOSAVE_MODIFF`.
    pub mods: ModCounts,
    /// Whether the buffer has an interval tree: set by the first text-property
    /// change, cleared when all of its text is deleted
    /// (`adjust_intervals_for_deletion`). `set-text-properties` with nil
    /// PROPERTIES answers nil and changes nothing when there is none.
    pub has_intervals: bool,
    /// Where the buffer sits in `(buffer-list)`: buffers are listed by
    /// ascending key; a new buffer takes the next key (the end), `record_buffer`
    /// a key before every other (the front), `bury-buffer` one after.
    pub list_order: i64,
}

impl EditBuffer {
    /// Make TEXT what this buffer holds: bytes as eight-bit characters in a
    /// multibyte buffer, and in a unibyte one each character as the byte
    /// `CHAR_TO_BYTE8` gives (`copy_text`).
    fn fit(&self, text: &mut [char]) {
        for c in text.iter_mut().filter(|c| !c.is_ascii()) {
            *c = match (chars::raw_byte(*c), self.multibyte) {
                (Some(b), true) => chars::eight_bit_char(b),
                (Some(b), false) => chars::unibyte_char(b),
                (None, true) => *c,
                (None, false) => chars::unibyte_char(*c as u32 as u8),
            };
        }
    }
}

/// What a new buffer's always-local slot starts as (buffer.c `reset_buffer`,
/// `reset_buffer_local_variables` and `Fget_buffer_create`).
#[derive(Clone, Serialize, Deserialize)]
pub enum SlotInit {
    /// A fixed value, whatever the default has since been set to.
    Value(Value),
    /// `bset_directory (b, BVAR (current_buffer, directory))`: the creating
    /// buffer's value.
    Inherit,
    /// `bset_undo_list (b, SREF (name, 0) != ' ' ? Qnil : Qt)`: undo is off in
    /// a buffer whose name starts with a space.
    UndoList,
}

/// A buffer's modification counters (buffer.h). A text change of N characters
/// advances `modiff` by `modiff_incr` (`floor(log2 N) + 1`) and sets
/// `chars_modiff` to it; a text-property change advances `modiff` by 1 only.
/// The buffer is modified while `save_modiff < modiff`.
#[derive(Clone, Copy)]
pub struct ModCounts {
    pub modiff: i64,
    pub chars_modiff: i64,
    pub save_modiff: i64,
    pub autosave_modiff: i64,
}

impl Default for ModCounts {
    /// `Fget_buffer_create` starts every counter at 1, and `reset_buffer` the
    /// auto-save counter at 0.
    fn default() -> Self {
        ModCounts {
            modiff: 1,
            chars_modiff: 1,
            save_modiff: 1,
            autosave_modiff: 0,
        }
    }
}

impl ModCounts {
    /// `modiff_incr` (lisp.h) for a change of LEN characters.
    pub fn incr(&mut self, len: usize) {
        self.modiff += if len == 0 { 1 } else { len.ilog2() as i64 + 1 };
    }
}

/// Adjust a marker-like position `m` for an insertion of `len` chars at `pos`.
/// `advance_at_pos` selects insertion-type t (a marker exactly at `pos` moves
/// past the inserted text) vs nil (it stays before it).
fn adj_ins(m: &mut usize, pos: usize, len: usize, advance_at_pos: bool) {
    if *m > pos || (advance_at_pos && *m == pos) {
        *m += len;
    }
}

/// Adjust a marker-like position `m` for a deletion of the region `[from, to)`.
fn adj_del(m: &mut usize, from: usize, to: usize) {
    if *m >= to {
        *m -= to - from;
    } else if *m > from {
        *m = from;
    }
}

/// Result of the most recent `string-match`, in *character* positions (elisp
/// indexes strings by character, not byte).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MatchData {
    pub subject: String,
    /// `spans[0]` is the whole match; `spans[n]` is capture group `n`. A group
    /// that did not participate is `None`.
    pub spans: Vec<Option<(usize, usize)>>,
    /// True if the last match was a buffer search: spans are 1-based buffer
    /// positions and `match-string` reads from `subject` accordingly.
    pub from_buffer: bool,
    /// The buffer slot a buffer match was made in (`last_thing_searched`), which
    /// `match-data` hands back as markers into it, or appends under INTEGERS.
    pub buffer: Option<usize>,
}

impl Default for ElispHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ElispHost {
    pub fn new() -> Self {
        let mut h = ElispHost {
            arena: Arena::default(),
            windows: Vec::new(),
            frames: Vec::new(),
            window_configs: Vec::new(),
            selected_window: 0,
            selected_frame: 0,
            window_count: 0,
            window_select_count: 0,
            buffer_order_seq: 0,
            last_window_start: HashMap::new(),
            point_before_last_command_or_undo: None,
            buffer_before_last_command_or_undo: None,
            obarray: HashMap::new(),
            builtin_count: 0,
            prelude_end: 0,
            specstack: Vec::new(),
            lex: None,
            dynamic_binding: false,
            eval_depth: 0,
            interactive_depths: Vec::new(),
            max_depth_sym: None,
            intrinsic_macro_cells: HashMap::new(),
            compiling_form: false,
            compile_interned: HashSet::new(),
            frame_stack: Vec::new(),
            error: None,
            pending_throw: None,
            catch_tags: Vec::new(),
            handlers: Vec::new(),
            signaled: None,
            pending_error: None,
            match_data: None,
            stdout_last: '\0',
            capture: None,
            stdin: StdinSource::Process,
            print_overflow: Cell::new(false),
            print_backquote_depth: Cell::new(0),
            print_labels: RefCell::new(HashMap::new()),
            print_next_label: Cell::new(1),
            print_being: RefCell::new(Vec::new()),
            print_circle_on: Cell::new(false),
            print_gensym_on: Cell::new(false),
            buffers: vec![EditBuffer {
                overlays: Vec::new(),
                name: Some("*scratch*".to_string()),
                self_obj: Value::Undef,
                multibyte: true,
                text: Vec::new(),
                props: Vec::new(),
                prop_bounds: Vec::new(),
                markers: Vec::new(),
                point: 1,
                begv: 1,
                zv: 1,
                mark: Value::Undef,
                se_markers: Vec::new(),
                restrict_stack: Vec::new(),
                locals: IndexMap::new(),
                local_map: Value::Undef,
                mods: ModCounts::default(),
                has_intervals: false,
                list_order: 0,
                inhibit_hooks: false,
            }],
            always_local: Vec::new(),
            current: 0,
            need_newline: false,
            load_buf: 0, // fixed below, once the slot exists
            string_props: HashMap::new(),
            closure_free: HashMap::new(),
            eval_lambda_raw: HashMap::new(),
            early_declarations: Vec::new(),
            subr_intspecs: HashMap::new(),
            compiler_macros: std::collections::HashSet::new(),
            empty_string: Value::Undef, // fixed below, once the arena exists
            empty_vector: Value::Undef,
            oclosure_meta: HashMap::new(),
            intercepts: Vec::new(),
            subr_aliased: std::collections::HashSet::new(),
            intercept_active: false,
            intercept_current: None,
            intercept_proceeded: false,
            form_lines: HashMap::new(),
        };
        crate::builtins::install(&mut h);
        // The default buffer's own object handle (allocated after the arena
        // exists, before `builtin_count` is fixed so it stays in the stable
        // built-in prefix and is never serialized as user heap).
        // The one shared empty string object (see `ElispHost::empty_string`),
        // allocated in the built-in prefix so its handle is stable across a
        // cache hit and it is never serialized as user heap.
        h.empty_string = h.alloc(Obj::Str(Arc::new(String::new())));
        h.empty_vector = h.alloc(Obj::Vector(Vec::new()));
        let scratch = h.alloc(Obj::Buffer(0));
        h.buffers[0].self_obj = scratch;
        // The other two buffers a bare `emacs -Q --batch` starts with, in the
        // order `buffer-list` reports them: `("*scratch*" " *Minibuf-0*"
        // "*Messages*")`. They are not decoration — `(get-buffer "*Messages*")`
        // answers a live buffer, `message` has somewhere to append, and the
        // leading space on ` *Minibuf-0*` is what marks it hidden. Created here
        // so they land in the built-in prefix alongside `*scratch*` and are
        // never serialized as user heap.
        let minibuf = h.new_buffer(" *Minibuf-0*".to_string());
        let minibuf = h.buffer_slot(&minibuf).expect("minibuffer slot");
        crate::window::init(&mut h, 0, minibuf);
        h.new_buffer("*Messages*".to_string());
        // The ` *load*` slot, reserved here (in the built-in prefix) but left dead
        // so it stays invisible to `buffer-list` until a file is actually loaded.
        // `emacs -Q --batch --eval` reports three buffers; `emacs -Q --batch -l
        // FILE` reports four, because `load` reads the file through a buffer of
        // its own (mule.el `load-with-code-conversion`: `(generate-new-buffer
        // " *load*")`). Reserving the slot up front rather than allocating it in
        // `eval_file` is what keeps the bytecode cache honest: the arena handle is
        // below `builtin_count`, so it is identical on the cache-hit and
        // cache-miss paths and is never serialized into the heap image.
        let load_slot = h.new_buffer(" *load*".to_string());
        h.load_buf = h.buffer_slot(&load_slot).expect("reserved load slot");
        h.buffers[h.load_buf].name = None;
        // The global obarray object — the value of the `obarray` variable. Its
        // symbol set lives in `self.obarray` (the HashMap), so its own `symbols`
        // map stays empty and `global` routes every lookup there. Allocated in
        // the built-in prefix so it is never serialized as user heap.
        let global_ob = h.alloc(Obj::Obarray(ObarrayData {
            symbols: HashMap::new(),
            global: true,
        }));
        if let Value::Obj(sid) = h.intern("obarray") {
            if let Some(Obj::Symbol(s)) = h.arena.get_mut(sid as usize) {
                s.value = Some(global_ob);
                s.special = true;
            }
        }
        // buffer.c: every buffer is multibyte here (there is no
        // `set-buffer-multibyte`), and the variable is SYMBOL_NOWRITE, so a
        // `setq`, `let` or `set-default` of it is `setting-constant` (see
        // `constant_symbol_name`).
        if let Value::Obj(sid) = h.intern("enable-multibyte-characters") {
            if let Some(Obj::Symbol(s)) = h.arena.get_mut(sid as usize) {
                s.value = Some(Value::Bool(true));
                s.special = true;
            }
        }
        h.builtin_count = h.arena.len();
        h
    }

    // ── arena / interning ──
    pub fn alloc(&mut self, obj: Obj) -> Value {
        // Every zero-length vector is `zero_vector` (see `empty_vector`). The
        // first allocation, during construction, is the singleton itself.
        if let Obj::Vector(items) = &obj {
            if items.is_empty() && !matches!(self.empty_vector, Value::Undef) {
                return self.empty_vector.clone();
            }
        }
        let id = self.arena.len() as u32;
        self.arena.push(obj);
        Value::Obj(id)
    }

    // ── string objects ──
    //
    // An elisp string is an arena cell ([`Obj::Str`]); a bare `Value::Str` is a
    // TRANSIENT — the form a builtin builds its result in before it is promoted
    // at the call boundary, and the form `str_view` hands back for reading. The
    // accessors below take either, so a builtin that only reads text never has
    // to know which one it was given.

    /// The current text of `v`, if `v` is a string (cell or transient).
    pub fn str_text<'a>(&'a self, v: &'a Value) -> Option<&'a str> {
        match v {
            Value::Str(s) => Some(s.as_str()),
            Value::Obj(id) => match self.arena.get(*id as usize) {
                Some(Obj::Str(s)) => Some(s.as_str()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The current text of `v` as a shared `Arc` — a refcount bump, not a copy.
    /// This is also the key `string_props` is stored under, so a caller that
    /// needs a string's properties must go through here rather than re-wrapping
    /// the text in a fresh `Arc`.
    pub fn str_arc(&self, v: &Value) -> Option<Arc<String>> {
        match v {
            Value::Str(s) => Some(Arc::clone(s)),
            Value::Obj(id) => match self.arena.get(*id as usize) {
                Some(Obj::Str(s)) => Some(Arc::clone(s)),
                _ => None,
            },
            _ => None,
        }
    }

    /// `v` viewed as a plain `Value::Str` when it is a string cell, so a
    /// `match` written against `Value::Str(..)` sees the cell's current text.
    /// Anything else (including a transient) comes back unchanged.
    ///
    /// The view is a refcount bump and is valid only until the string is
    /// written: it carries the text, not the identity. A builtin that STORES
    /// its argument (`cons`, `list`, `puthash`, `aset` into a vector) must store
    /// the original value, never the view, or the stored string would no longer
    /// be `eq` to the one the caller passed.
    pub fn str_view(&self, v: &Value) -> Value {
        match v {
            Value::Obj(id) => match self.arena.get(*id as usize) {
                Some(Obj::Str(s)) => Value::Str(Arc::clone(s)),
                _ => v.clone(),
            },
            _ => v.clone(),
        }
    }

    /// Whether `v` is a string — `stringp`.
    pub fn is_string(&self, v: &Value) -> bool {
        self.str_text(v).is_some()
    }

    /// Allocate a fresh elisp string object holding `s`.
    ///
    /// The empty string is the one shared object Emacs shares
    /// (`ElispHost::empty_string`); everything else gets its own cell, because
    /// two separately-built strings are never `eq` in Emacs.
    pub fn new_string(&mut self, s: impl Into<String>) -> Value {
        self.new_string_arc(Arc::new(s.into()))
    }

    /// [`Self::new_string`] for text that is already behind an `Arc` — keeps the
    /// allocation (and therefore any `string_props` entry keyed on it) intact.
    pub fn new_string_arc(&mut self, s: Arc<String>) -> Value {
        if s.is_empty() {
            return self.empty_string.clone();
        }
        let s = match chars::normalize(&s) {
            Some(text) => {
                let multibyte = Arc::new(text);
                self.string_carry_all(&multibyte, &s);
                multibyte
            }
            None => s,
        };
        self.alloc(Obj::Str(s))
    }

    /// [`Self::new_string`] that also hands back the `Arc` the fresh cell holds.
    ///
    /// `string_props` is keyed by that `Arc`, so a caller that carries text
    /// properties onto the string it just built needs it. Looking it up again
    /// through [`Self::str_arc`] would work but costs a second arena probe and
    /// invites the caller to key on a *re-wrapped* `Arc`, which would silently
    /// address a different (empty) property entry.
    pub fn new_string_keyed(&mut self, s: String) -> (Value, Arc<String>) {
        let v = self.new_string(s);
        // Read the `Arc` back OUT of the cell rather than handing back the one
        // that went in: an empty string is the one shared `empty_string` object,
        // whose `Arc` is not the caller's.
        let arc = self.str_arc(&v).expect("new_string yields a string cell");
        (v, arc)
    }

    /// Promote a transient `Value::Str` into a string object. Values that are
    /// already objects (and non-strings) pass through untouched, so this is
    /// idempotent and safe to apply at every boundary a value crosses.
    pub fn promote_string(&mut self, v: Value) -> Value {
        match v {
            Value::Str(s) => self.new_string_arc(s),
            other => other,
        }
    }

    /// Replace a string object's text in place. Every reference to the object
    /// sees the new text — that is the whole point of the cell.
    ///
    /// The text-property entry travels with it: `string_props` is keyed by the
    /// `Arc` allocation, and a write installs a fresh one, so without the
    /// re-key `(aset (propertize "abc" 'p 1) 0 ?z)` would drop the property that
    /// Emacs keeps (`#("zbc" 0 3 (p 1))`).
    ///
    /// Answers `false` when `v` is not a string cell (a transient cannot be
    /// written through — there is nothing shared to write to).
    pub fn set_string_text(&mut self, v: &Value, text: String) -> bool {
        let Value::Obj(id) = v else { return false };
        let Some(Obj::Str(old)) = self.arena.get(*id as usize) else {
            return false;
        };
        let old_key = Arc::as_ptr(old) as usize;
        let fresh = Arc::new(chars::normalize(&text).unwrap_or(text));
        let new_key = Arc::as_ptr(&fresh) as usize;
        if let Some((_, props, bounds)) = self.string_props.remove(&old_key) {
            self.string_props
                .insert(new_key, (Arc::downgrade(&fresh), props, bounds));
        }
        self.arena[*id as usize] = Obj::Str(fresh);
        true
    }

    /// The only way to make an elisp integer: a value inside fixnum range is a
    /// `Value::Int`, anything else a heap `Obj::Bignum`.
    ///
    /// Normalizing here is what lets the rest of the interpreter stay simple —
    /// `eql`, `equal`, `sxhash` and the printer never have to consider a bignum
    /// that happens to hold a small value, because one cannot exist.
    pub fn make_integer(&mut self, n: BigInt) -> Value {
        use num_traits::ToPrimitive;
        match n.to_i64() {
            Some(i) if (MOST_NEGATIVE_FIXNUM..=MOST_POSITIVE_FIXNUM).contains(&i) => Value::Int(i),
            _ => self.alloc(Obj::Bignum(n)),
        }
    }

    /// The integer value of `v`, if it is one (fixnum or bignum).
    pub fn as_bigint(&self, v: &Value) -> Option<BigInt> {
        match v {
            Value::Int(n) => Some(BigInt::from(*n)),
            Value::Obj(_) => match self.obj(v) {
                Some(Obj::Bignum(b)) => Some(b.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether `v` is an integer (fixnum or bignum) — elisp `integerp`.
    pub fn is_integer(&self, v: &Value) -> bool {
        matches!(v, Value::Int(_)) || matches!(self.obj(v), Some(Obj::Bignum(_)))
    }

    /// Whether `v` is a number — elisp `numberp`.
    pub fn is_number(&self, v: &Value) -> bool {
        matches!(v, Value::Int(_) | Value::Float(_)) || self.is_bignum(v)
    }

    /// Whether `v` is specifically a bignum — elisp `bignump`.
    pub fn is_bignum(&self, v: &Value) -> bool {
        matches!(self.obj(v), Some(Obj::Bignum(_)))
    }

    /// Apply a fusevm arithmetic/comparison op to two elisp numbers.
    ///
    /// Reached only from the numeric hook, i.e. only for the operands fusevm
    /// could not compute natively. Integer arithmetic is exact (promoting to a
    /// bignum as needed); any float operand makes the result a float, as in
    /// Emacs. Comparison is exact for *every* pair — including an integer
    /// against a float, which Emacs decides on real values and not on `f64`
    /// images (see [`num_cmp`]).
    pub fn apply_num_op(&mut self, op: NumOp, a: Num, b: Num) -> Result<Value, String> {
        use NumOp::*;
        // Comparisons first: they answer a bool for any pair, and no comparison
        // may detour through `f64` — not integer/integer (which would call 2^62
        // and 2^62+1 equal) and not integer/float either, which is why
        // [`num_cmp`] compares exact values throughout.
        if matches!(op, Lt | Gt | Le | Ge | Eq | Ne) {
            let ord = match num_cmp(&a, &b) {
                Some(o) => o,
                // A NaN operand: every comparison is false, `/=` is true.
                None => return Ok(Value::Bool(matches!(op, Ne))),
            };
            let yes = match op {
                Lt => ord.is_lt(),
                Gt => ord.is_gt(),
                Le => ord.is_le(),
                Ge => ord.is_ge(),
                Eq => ord.is_eq(),
                _ => ord.is_ne(),
            };
            return Ok(Value::Bool(yes));
        }

        match (a, b) {
            (Num::Int(x), Num::Int(y)) => {
                let r = match op {
                    Add => x + y,
                    Sub => x - y,
                    Mul => x * y,
                    Neg => -x,
                    Mod => {
                        if y == BigInt::from(0) {
                            return Err("arith-error".to_string());
                        }
                        x % y
                    }
                    // `/` and `expt` are elisp builtins, not lowered to VM ops, so
                    // the VM never asks us for them with integer operands.
                    Div | Pow => return Ok(Value::Float(bigint_to_f64(&x) / bigint_to_f64(&y))),
                    Lt | Gt | Le | Ge | Eq | Ne => unreachable!("handled above"),
                };
                Ok(self.make_integer(r))
            }
            // Float-contagious, exactly like Emacs.
            (a, b) => {
                let (x, y) = (a.to_f64(), b.to_f64());
                Ok(Value::Float(match op {
                    Add => x + y,
                    Sub => x - y,
                    Mul => x * y,
                    Neg => -x,
                    Div => x / y,
                    Mod => x % y,
                    Pow => x.powf(y),
                    Lt | Gt | Le | Ge | Eq | Ne => unreachable!("handled above"),
                }))
            }
        }
    }
    pub fn intern(&mut self, name: &str) -> Value {
        if let Some(&id) = self.obarray.get(name) {
            // The compiler RESOLVING a name claims it exactly as creating it
            // does: the chunk that comes out references this handle, and a warm
            // hit does not compile, so the image has to carry the symbol
            // interned or the replay hands the call site an orphan.
            //
            // Only creation was recorded before, and elisprs compiles and runs
            // form by form — so a name a RUNNING form interned first (`(setf
            // point3--z)`, which `oclosure-define` installs at run time) and a
            // LATER form compiled against was written out uninterned. On the
            // warm hit the restored symbol was not the obarray's, the replayed
            // `oclosure-define` defined the function on the obarray's one, and
            // the call site answered `void-function (setf point3--z)` —
            // examples/oclosure.el passed cold and failed warm.
            //
            // The `zqleak` leak this flag exists to stop is untouched: a symbol
            // a run interns out of DATA is only claimed here if the compiler
            // asked for that name too, which means the file spells it.
            if self.compiling_form {
                self.compile_interned.insert(id);
            }
            return Value::Obj(id);
        }
        let id = self.arena.len() as u32;
        // `intern_driver` (lread.c) gives a `:`-prefixed name interned in the
        // standard obarray the keyword treatment: the symbol becomes its own
        // value, is declared special, and its value cell is made constant. That
        // is why `(symbol-value :a)` is `:a` and `(boundp :a)` is `t` for a
        // keyword nothing has ever mentioned before. The treatment is keyed on
        // the obarray, so `make_symbol` and the private-obarray `intern` below
        // deliberately do not apply it — a `:`-spelled symbol outside the
        // standard obarray is an ordinary, writable, unbound symbol.
        let keyword = name.starts_with(':');
        self.arena.push(Obj::Symbol(SymbolData {
            name: name.to_string(),
            value: keyword.then_some(Value::Obj(id)),
            function: None,
            special: keyword,
            buffer_local_auto: false,
            alias_of: None,
        }));
        self.obarray.insert(name.to_string(), id);
        if self.compiling_form {
            self.compile_interned.insert(id);
        }
        Value::Obj(id)
    }
    /// Allocate a fresh *uninterned* symbol: it carries `name` but is not put in
    /// the obarray, so each call yields a distinct object (`make-symbol`).
    pub fn make_symbol(&mut self, name: &str) -> Value {
        self.alloc(Obj::Symbol(SymbolData {
            name: name.to_string(),
            value: None,
            function: None,
            special: false,
            buffer_local_auto: false,
            alias_of: None,
        }))
    }
    pub fn obj(&self, v: &Value) -> Option<&Obj> {
        match v {
            Value::Obj(id) => self.arena.get(*id as usize),
            _ => None,
        }
    }
    // ── first-class obarrays (`obarray-make` and friends) ──
    /// `(intern NAME OB)` into the private obarray at arena id `ob_id`: return the
    /// existing interned symbol if present, else create a fresh symbol (like
    /// `make-symbol`) and record it. Mirrors C `intern`, which allocates a new
    /// symbol on a miss.
    pub fn obarray_intern(&mut self, ob_id: u32, name: &str) -> Value {
        if let Some(Obj::Obarray(d)) = self.arena.get(ob_id as usize) {
            if let Some(&sid) = d.symbols.get(name) {
                return Value::Obj(sid);
            }
        }
        let sym = self.make_symbol(name);
        if let Value::Obj(sid) = sym {
            if let Some(Obj::Obarray(d)) = self.arena.get_mut(ob_id as usize) {
                d.symbols.insert(name.to_string(), sid);
            }
        }
        sym
    }
    /// `(intern-soft NAME OB)` into the private obarray at arena id `ob_id`: the
    /// interned symbol if present, else `nil` (`Value::Undef`).
    pub fn obarray_intern_soft(&self, ob_id: u32, name: &str) -> Value {
        match self.arena.get(ob_id as usize) {
            Some(Obj::Obarray(d)) => d
                .symbols
                .get(name)
                .map(|&sid| Value::Obj(sid))
                .unwrap_or(Value::Undef),
            _ => Value::Undef,
        }
    }
    /// `(unintern NAME OB)` from the private obarray at arena id `ob_id`: remove
    /// the mapping, returning whether a symbol was actually removed.
    pub fn obarray_unintern(&mut self, ob_id: u32, name: &str) -> bool {
        match self.arena.get_mut(ob_id as usize) {
            Some(Obj::Obarray(d)) => d.symbols.remove(name).is_some(),
            _ => false,
        }
    }
    /// `(unintern NAME)` from the global obarray: drop NAME's mapping (the symbol
    /// object itself survives in the arena but is no longer interned), returning
    /// whether it was present.
    pub fn obarray_unintern_global(&mut self, name: &str) -> bool {
        self.obarray.remove(name).is_some()
    }
    /// The symbol objects interned in an obarray (private map values, or the
    /// global obarray's), for `mapatoms`.
    pub fn obarray_symbols(&self, ob: &Value) -> Vec<Value> {
        match self.obj(ob) {
            Some(Obj::Obarray(d)) if d.global => {
                self.obarray.values().map(|&id| Value::Obj(id)).collect()
            }
            Some(Obj::Obarray(d)) => d.symbols.values().map(|&id| Value::Obj(id)).collect(),
            _ => Vec::new(),
        }
    }
    /// Public form of `Self::sym_handle`: the arena handle of `v` if it is a
    /// symbol object, else `None`. Used by the OClosure builtins.
    pub fn as_sym_handle(&self, v: &Value) -> Option<u32> {
        self.sym_handle(v)
    }
    fn sym_handle(&self, v: &Value) -> Option<u32> {
        match v {
            Value::Obj(id) if matches!(self.arena.get(*id as usize), Some(Obj::Symbol(_))) => {
                Some(*id)
            }
            _ => None,
        }
    }
    pub fn sym_name(&self, v: &Value) -> Option<String> {
        match self.obj(v) {
            Some(Obj::Symbol(s)) => Some(s.name.clone()),
            _ => match v {
                Value::Bool(true) => Some("t".to_string()),
                _ if el_nil(v) => Some("nil".to_string()),
                _ => None,
            },
        }
    }
    /// True if the symbol object at `id` is the one the standard obarray holds
    /// under its own name — i.e. it was produced by `intern`, not `make-symbol`
    /// and not `(intern NAME PRIVATE-OBARRAY)`.
    fn interned_in_standard_obarray(&self, id: u32) -> bool {
        match &self.arena[id as usize] {
            Obj::Symbol(s) => self.obarray.get(&s.name) == Some(&id),
            _ => false,
        }
    }
    /// `(keywordp V)` — V is a symbol interned in the *standard* obarray whose
    /// name begins with `:`.
    ///
    /// The obarray is part of the test, not just the spelling: Emacs applies the
    /// keyword treatment in `intern_driver` only for `initial_obarray`, so
    /// `(keywordp (make-symbol ":u"))` and `(keywordp (intern ":u" (obarray-make)))`
    /// are both nil even though the names start with a colon. `:` itself is a
    /// keyword — there is no exception for the one-character name.
    pub fn is_keyword(&self, v: &Value) -> bool {
        match self.sym_handle(v) {
            Some(id) => match &self.arena[id as usize] {
                Obj::Symbol(s) => s.name.starts_with(':') && self.interned_in_standard_obarray(id),
                _ => false,
            },
            None => false,
        }
    }
    /// The name of the constant symbol `v` denotes, if writing its value cell is
    /// forbidden; None for every ordinary symbol.
    ///
    /// Emacs marks `nil`, `t`, and every standard-obarray keyword constant
    /// (`make_symbol_constant`), and `set_internal` — the single funnel under
    /// `set`, `setq`, `set-default`, `makunbound`, `let`, and
    /// `make-local-variable` — signals `setting-constant` for them. An
    /// uninterned symbol merely *named* "t" is not constant, so the check is on
    /// obarray identity rather than on the name alone.
    pub fn constant_symbol_name(&self, v: &Value) -> Option<String> {
        if matches!(v, Value::Bool(true)) {
            return Some("t".to_string());
        }
        if el_nil(v) {
            return Some("nil".to_string());
        }
        let id = self.sym_handle(v)?;
        let Obj::Symbol(s) = &self.arena[id as usize] else {
            return None;
        };
        // `enable-multibyte-characters` is buffer.c's SYMBOL_NOWRITE variable.
        let constant_name = s.name == "nil"
            || s.name == "t"
            || s.name.starts_with(':')
            || s.name == "enable-multibyte-characters";
        (constant_name && self.interned_in_standard_obarray(id)).then(|| s.name.clone())
    }
    /// `Err("setting-constant: NAME")` if `v` names a constant symbol.
    pub fn check_settable(&self, v: &Value) -> Result<(), String> {
        match self.constant_symbol_name(v) {
            Some(name) => Err(format!("setting-constant: {name}")),
            None => Ok(()),
        }
    }

    // ── cons ──
    pub fn cons(&mut self, a: Value, b: Value) -> Value {
        self.alloc(Obj::Cons(a, b))
    }
    pub fn list_from(&mut self, items: Vec<Value>) -> Value {
        let mut acc = Value::Undef;
        for x in items.into_iter().rev() {
            acc = self.cons(x, acc);
        }
        acc
    }
    pub fn list_vec(&self, v: &Value) -> Option<Vec<Value>> {
        let mut out = Vec::new();
        let mut cur = v.clone();
        loop {
            if el_nil(&cur) {
                return Some(out);
            }
            match &cur {
                Value::Obj(id) => match self.arena.get(*id as usize) {
                    Some(Obj::Cons(a, d)) => {
                        out.push(a.clone());
                        let next = d.clone();
                        cur = next;
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
    }
    /// Coerce any sequence — list, vector, or string — to a `Vec<Value>` (string
    /// chars become integer char codes). `mapcar`/`seq-*` accept all of these.
    pub fn seq_vec(&self, v: &Value) -> Option<Vec<Value>> {
        match v {
            Value::Str(s) => Some(
                s.chars()
                    .map(|c| Value::Int(i64::from(chars::code(c))))
                    .collect(),
            ),
            Value::Obj(id) => match self.arena.get(*id as usize) {
                Some(Obj::Str(s)) => Some(
                    s.chars()
                        .map(|c| Value::Int(i64::from(chars::code(c))))
                        .collect(),
                ),
                Some(Obj::Vector(items)) => Some(items.clone()),
                // A bool-vector's elements are `t`/`nil`.
                Some(Obj::BoolVector(bits)) => Some(
                    bits.iter()
                        .map(|&b| if b { Value::Bool(true) } else { Value::Undef })
                        .collect(),
                ),
                _ => self.list_vec(v),
            },
            _ => self.list_vec(v),
        }
    }

    // ── symbol cells (dynamic / value cell) ──
    /// Follow the `defvaralias` chain from SYM's handle to the base variable's
    /// handle (Emacs `indirect_variable`). Ordinary variables resolve to
    /// themselves. Bounded to break any accidental cycle.
    pub fn indirect_var(&self, id: u32) -> u32 {
        let mut cur = id;
        for _ in 0..64 {
            match self.arena.get(cur as usize) {
                Some(Obj::Symbol(s)) => match s.alias_of {
                    Some(base) if base != cur => cur = base,
                    _ => return cur,
                },
                _ => return cur,
            }
        }
        cur
    }
    /// `(defvaralias ALIAS BASE)` — make ALIAS forward all value operations to
    /// BASE (Emacs `Fdefvaralias`). If BASE is unbound and ALIAS holds a value,
    /// BASE inherits it; BASE (and thus ALIAS) becomes special. Returns BASE.
    /// Signals `cyclic-variable-indirection` if the alias chain would loop.
    pub fn defvaralias(&mut self, alias: &Value, base: &Value) -> Result<Value, String> {
        // A constant cannot be given a forwarding cell. `Fdefvaralias` reports
        // this as a plain `error`, not as `setting-constant`, and names the
        // alias. (The `error: ` prefix is stripped by `make_error_object`, which
        // splits on the first colon only, so the message keeps its own colon.)
        if let Some(name) = self.constant_symbol_name(alias) {
            return Err(format!("error: Cannot make a constant an alias: {name}"));
        }
        let aid = self
            .sym_handle(alias)
            .ok_or_else(|| self.wrong_type_symbolp(alias))?;
        let bid = self
            .sym_handle(base)
            .ok_or_else(|| self.wrong_type_symbolp(base))?;
        // Reject a chain that would make BASE indirect back to ALIAS.
        let mut probe = bid;
        for _ in 0..64 {
            if probe == aid {
                return Err(format!(
                    "cyclic-variable-indirection: {}",
                    self.sym_name(alias).unwrap_or_default()
                ));
            }
            match self.arena.get(probe as usize) {
                Some(Obj::Symbol(s)) => match s.alias_of {
                    Some(next) if next != probe => probe = next,
                    _ => break,
                },
                _ => break,
            }
        }
        let base_id = self.indirect_var(bid);
        // If BASE is void but ALIAS has a value, BASE inherits ALIAS's value.
        let base_void =
            matches!(self.arena.get(base_id as usize), Some(Obj::Symbol(s)) if s.value.is_none());
        if base_void {
            let alias_val = match self.arena.get(aid as usize) {
                Some(Obj::Symbol(s)) => s.value.clone(),
                _ => None,
            };
            if let Some(val) = alias_val {
                if let Obj::Symbol(s) = &mut self.arena[base_id as usize] {
                    s.value = Some(val);
                }
            }
        }
        // Aliased variables are special (Emacs marks the base variable forwarded).
        if let Obj::Symbol(s) = &mut self.arena[base_id as usize] {
            s.special = true;
        }
        if let Obj::Symbol(s) = &mut self.arena[aid as usize] {
            s.alias_of = Some(base_id);
            s.special = true;
        }
        Ok(base.clone())
    }
    /// Assign a variable reference (`setq`): a lexical binding shadows both the
    /// buffer-local and the global cell.
    pub fn set_value(&mut self, v: &Value, val: Value) -> Result<(), String> {
        self.set_value_in(v, val, true)
    }
    /// The `set` primitive: data.c `Fset` goes through `set_internal`, which
    /// never sees a lexical binding — `(let ((x 1)) (set 'x 2) x)` is 1 and
    /// leaves the global `x` at 2.
    pub fn set_dynamic_value(&mut self, v: &Value, val: Value) -> Result<(), String> {
        self.set_value_in(v, val, false)
    }
    fn set_value_in(&mut self, v: &Value, val: Value, lexical: bool) -> Result<(), String> {
        self.check_settable(v)?;
        // data.c `set_internal`: `CHECK_SYMBOL (symbol)`.
        let Some(id0) = self.sym_handle(v) else {
            return Err(self.signal_wrong_type("symbolp", v));
        };
        let id = self.indirect_var(id0);
        if lexical && self.lex.as_ref().is_some_and(|s| s.set(id, &val)) {
            return Ok(());
        }
        // Write the current buffer's local slot if it already has one, or if the
        // variable is automatically buffer-local (create the local on first set).
        let bi = self.cur_buf_idx();
        if self.buffers[bi].locals.contains_key(&id)
            || (self.is_auto_local(id) && !self.let_shadows_buffer_binding(id, bi))
        {
            self.buffers[bi].locals.insert(id, Some(val));
            return Ok(());
        }
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.value = Some(val);
        }
        Ok(())
    }
    /// data.c `let_shadows_buffer_binding_p`: a `let` made in buffer BI bound
    /// the default of automatically buffer-local ID, so setting it in BI sets
    /// that default instead of creating a local. In another buffer it does
    /// create one.
    fn let_shadows_buffer_binding(&self, id: u32, bi: usize) -> bool {
        self.specstack
            .iter()
            .any(|e| matches!(e, SpecEntry::Global(i, b, _) if *i == id && *b == bi))
    }
    fn is_auto_local(&self, id: u32) -> bool {
        matches!(self.arena.get(id as usize), Some(Obj::Symbol(s)) if s.buffer_local_auto)
    }

    // ── buffer-local variables ──
    /// `(make-local-variable SYM)` — give SYM a buffer-local binding in the
    /// current buffer. The local starts with the value SYM currently has (its
    /// default), snapshotting it; a void default yields a void local. No-op if a
    /// local already exists. Returns SYM.
    pub fn make_local_variable(&mut self, v: &Value) -> Result<Value, String> {
        self.check_settable(v)?;
        let id0 = self
            .sym_handle(v)
            .ok_or_else(|| self.wrong_type_symbolp(v))?;
        let id = self.indirect_var(id0);
        let bi = self.cur_buf_idx();
        if !self.buffers[bi].locals.contains_key(&id) {
            let snapshot = match &self.arena[id as usize] {
                Obj::Symbol(s) => s.value.clone(),
                _ => None,
            };
            self.buffers[bi].locals.insert(id, snapshot);
        }
        Ok(v.clone())
    }
    /// `(make-variable-buffer-local SYM)` — mark SYM automatically buffer-local
    /// (and special, like Emacs). Returns SYM.
    pub fn make_variable_buffer_local(&mut self, v: &Value) -> Result<Value, String> {
        self.check_settable(v)?;
        let id0 = self
            .sym_handle(v)
            .ok_or_else(|| self.wrong_type_symbolp(v))?;
        let id = self.indirect_var(id0);
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.buffer_local_auto = true;
            s.special = true;
        }
        Ok(v.clone())
    }
    /// `(local-variable-p SYM BUFFER)` — non-nil if SYM has a buffer-local
    /// binding in the buffer at index BI.
    pub fn local_variable_p(&self, v: &Value, bi: usize) -> bool {
        match self.sym_handle(v) {
            Some(id) => self.buffers[bi].locals.contains_key(&self.indirect_var(id)),
            None => false,
        }
    }
    /// Register SYM as an always-local per-buffer slot whose new-buffer value
    /// is INIT. Every existing buffer gets a local holding the value SYM has
    /// there now, as the C slot would have had all along.
    pub fn make_always_local(&mut self, v: &Value, init: SlotInit) -> Result<Value, String> {
        let id0 = self
            .sym_handle(v)
            .ok_or("--make-always-local--: not a symbol")?;
        let id = self.indirect_var(id0);
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.special = true;
        }
        let default = match &self.arena[id as usize] {
            Obj::Symbol(s) => s.value.clone(),
            _ => None,
        };
        for b in &mut self.buffers {
            b.locals.entry(id).or_insert_with(|| default.clone());
        }
        self.always_local.retain(|(s, _)| *s != id);
        self.always_local.push((id, init));
        Ok(v.clone())
    }
    /// The always-local slots a buffer named NAME starts with, made while the
    /// current buffer is still the creator.
    fn initial_slots(&self, name: &str) -> IndexMap<u32, Option<Value>> {
        let creator = &self.buffers[self.cur_buf_idx()];
        self.always_local
            .iter()
            .map(|(id, init)| {
                let val = match init {
                    SlotInit::Value(v) => Some(v.clone()),
                    SlotInit::Inherit => creator.locals.get(id).cloned().flatten(),
                    SlotInit::UndoList => Some(if name.starts_with(' ') {
                        Value::Bool(true)
                    } else {
                        Value::Undef
                    }),
                };
                (*id, val)
            })
            .collect()
    }
    /// Whether any buffer has a local binding of SYM: Emacs's
    /// `SYMBOL_LOCALIZED`, as opposed to a plain variable.
    pub fn has_any_local(&self, v: &Value) -> bool {
        self.sym_handle(v).is_some_and(|id0| {
            let id = self.indirect_var(id0);
            self.buffers.iter().any(|b| b.locals.contains_key(&id))
        })
    }
    /// Whether SYM is automatically buffer-local, the case in which
    /// `local-variable-if-set-p` answers t without consulting BUFFER.
    pub fn is_auto_local_var(&self, v: &Value) -> bool {
        self.sym_handle(v)
            .is_some_and(|id0| self.is_auto_local(self.indirect_var(id0)))
    }
    /// `(kill-local-variable SYM)` — remove the current buffer's local binding for
    /// SYM (the default becomes effective again). Returns SYM.
    /// data.c `CHECK_SYMBOL`: `(wrong-type-argument symbolp OBJECT)`.
    pub fn wrong_type_symbolp(&self, v: &Value) -> String {
        format!("wrong-type-argument: symbolp {}", self.print(v, true))
    }
    pub fn kill_local_variable(&mut self, v: &Value) -> Result<Value, String> {
        if self.sym_handle(v).is_none() && !el_nil(v) && !matches!(v, Value::Bool(true)) {
            return Err(self.wrong_type_symbolp(v));
        }
        if let Some(id0) = self.sym_handle(v) {
            let id = self.indirect_var(id0);
            // data.c `Fkill_local_variable`: a per-buffer slot resets only when
            // its `buffer_local_flags` index is positive; an always-local one
            // (index -1) keeps its value.
            if self.always_local.iter().any(|(s, _)| *s == id) {
                return Ok(v.clone());
            }
            let bi = self.cur_buf_idx();
            self.buffers[bi].locals.shift_remove(&id);
        }
        Ok(v.clone())
    }
    /// Symbol handles with a buffer-local binding in the current buffer, for the
    /// prelude port of `kill-all-local-variables`/`buffer-local-variables`.
    pub fn buffer_local_symbols(&mut self) -> Value {
        let ids: Vec<u32> = self.buffers[self.cur_buf_idx()]
            .locals
            .keys()
            .copied()
            .collect();
        let items: Vec<Value> = ids.into_iter().map(Value::Obj).collect();
        self.list_from(items)
    }
    /// `(use-local-map MAP)` — install MAP as the current buffer's local keymap.
    pub fn use_local_map(&mut self, map: Value) {
        let bi = self.cur_buf_idx();
        self.buffers[bi].local_map = map;
    }
    /// `(current-local-map)` — the current buffer's local keymap, or nil.
    pub fn current_local_map(&self) -> Value {
        self.buffers[self.cur_buf_idx()].local_map.clone()
    }
    /// `(buffer-local-value SYM BUFFER)` — SYM's value in BUFFER: its buffer-local
    /// slot if present, else the global default. Skips lexical bindings (this reads
    /// a buffer's variable, not the caller's scope). `buf_idx` is BUFFER's slot; the
    /// caller resolves it (defaulting to the current buffer).
    pub fn buffer_local_or_default(&self, v: &Value, buf_idx: usize) -> Result<Value, String> {
        if let Some(id0) = self.sym_handle(v) {
            let id = self.indirect_var(id0);
            if let Some(slot) = self.buffers[buf_idx].locals.get(&id) {
                return slot.clone().ok_or_else(|| {
                    format!("void-variable: {}", self.sym_name(v).unwrap_or_default())
                });
            }
        }
        self.raw_global_value(v)
    }
    /// Clear a symbol's global value cell (`makunbound`). Lexical bindings are
    /// left untouched — they shadow the cell and unwind on their own.
    pub fn unset_value(&mut self, v: &Value) -> Result<(), String> {
        self.check_settable(v)?;
        let id0 = self
            .sym_handle(v)
            .ok_or_else(|| self.wrong_type_symbolp(v))?;
        let id = self.indirect_var(id0);
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.value = None;
        }
        Ok(())
    }
    /// Read a variable reference. Precedence: lexical binding, then the current
    /// buffer's local binding, then the global (default) value cell.
    pub fn get_value(&self, v: &Value) -> Result<Value, String> {
        self.get_value_in(v, true)
    }
    /// The dynamic value only — what data.c `Fsymbol_value` and `Fboundp` read.
    /// A lexical binding is invisible to them: under `lexical-binding` t,
    /// `(let ((x 1)) (boundp 'x))` is nil.
    pub fn get_dynamic_value(&self, v: &Value) -> Result<Value, String> {
        self.get_value_in(v, false)
    }
    fn get_value_in(&self, v: &Value, lexical: bool) -> Result<Value, String> {
        if let Some(id0) = self.sym_handle(v) {
            let id = self.indirect_var(id0);
            if lexical {
                if let Some(val) = self.lex.as_ref().and_then(|s| s.lookup(id)) {
                    return Ok(val);
                }
            }
            if let Some(slot) = self.buffers[self.cur_buf_idx()].locals.get(&id) {
                return slot.clone().ok_or_else(|| {
                    format!("void-variable: {}", self.sym_name(v).unwrap_or_default())
                });
            }
            return match &self.arena[id as usize] {
                Obj::Symbol(s) => s
                    .value
                    .clone()
                    .ok_or_else(|| format!("void-variable: {}", s.name)),
                _ => Err(self.wrong_type_symbolp(v)),
            };
        }
        // `nil` and `t` are self-evaluating symbols; `nil` arrives either as
        // `Undef` (a literal) or as `Bool(false)` (a comparison that answered
        // false), and both are the same symbol.
        match v {
            Value::Bool(true) => Ok(Value::Bool(true)),
            _ if el_nil(v) => Ok(Value::Undef),
            _ => Err(self.wrong_type_symbolp(v)),
        }
    }
    /// Index of the current buffer.
    fn cur_buf_idx(&self) -> usize {
        self.current
    }
    /// The global (default) value cell, bypassing lexical and buffer-local
    /// bindings — the reader used by `default-value`/`default-boundp`.
    pub fn raw_global_value(&self, v: &Value) -> Result<Value, String> {
        if let Some(id0) = self.sym_handle(v) {
            let id = self.indirect_var(id0);
            return match &self.arena[id as usize] {
                Obj::Symbol(s) => s
                    .value
                    .clone()
                    .ok_or_else(|| format!("void-variable: {}", s.name)),
                _ => Err(self.wrong_type_symbolp(v)),
            };
        }
        // `nil` and `t` are self-evaluating symbols; `nil` arrives either as
        // `Undef` (a literal) or as `Bool(false)` (a comparison that answered
        // false), and both are the same symbol.
        match v {
            Value::Bool(true) => Ok(Value::Bool(true)),
            _ if el_nil(v) => Ok(Value::Undef),
            _ => Err(self.wrong_type_symbolp(v)),
        }
    }
    /// True if the global (default) value cell is bound (`default-boundp`).
    pub fn default_boundp_raw(&self, v: &Value) -> bool {
        // `nil`, `t`, and keywords are their own value and can never be void.
        // `nil` and `t` are not arena symbols here, so the handle lookup below
        // would otherwise call them unbound and let `(defvar nil 1)` try a write.
        if self.constant_symbol_name(v).is_some() {
            return true;
        }
        match self.sym_handle(v) {
            Some(id0) => {
                let id = self.indirect_var(id0);
                matches!(self.arena.get(id as usize), Some(Obj::Symbol(s)) if s.value.is_some())
            }
            None => false,
        }
    }
    /// Write the global (default) value cell directly (`set-default`), bypassing
    /// lexical and buffer-local bindings.
    pub fn set_raw_global(&mut self, v: &Value, val: Value) -> Result<(), String> {
        self.check_settable(v)?;
        let id0 = self
            .sym_handle(v)
            .ok_or_else(|| self.wrong_type_symbolp(v))?;
        let id = self.indirect_var(id0);
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.value = Some(val);
        }
        Ok(())
    }
    /// Mark a symbol special (dynamically scoped) — used by `defvar`/`defconst`.
    /// eval.c `Fdefvar` with no VALUE: under lexical binding, a variable that
    /// is not already special becomes dynamically bound for the rest of the
    /// current scope only — a bare symbol consed onto the environment — and
    /// `special-variable-p` stays nil. Under dynamic binding it does nothing.
    pub fn declare_special_locally(&mut self, v: &Value) {
        let Some(id0) = self.sym_handle(v) else {
            return;
        };
        let id = self.indirect_var(id0);
        if !self.dynamic_binding && !self.is_special(id) {
            self.lex = Some(Rc::new(Scope::declaration(id, self.lex.take())));
        }
    }
    pub fn set_special(&mut self, v: &Value) {
        if let Some(id) = self.sym_handle(v) {
            if let Obj::Symbol(s) = &mut self.arena[id as usize] {
                s.special = true;
            }
        }
    }
    fn is_special(&self, id: u32) -> bool {
        matches!(self.arena.get(id as usize), Some(Obj::Symbol(s)) if s.special)
    }
    /// True if V is a symbol marked special (defvar/defconst), for `special-variable-p`.
    pub fn symbol_special(&self, v: &Value) -> bool {
        // `nil`, `t`, and keywords are permanently declared special, so
        // `special-variable-p` answers t for them even though no `defvar` ever
        // mentioned them.
        if self.constant_symbol_name(v).is_some() {
            return true;
        }
        self.sym_handle(v)
            .map(|id| self.is_special(self.indirect_var(id)))
            .unwrap_or(false)
    }
    pub fn set_function_value(&mut self, sym: &Value, def: Value) -> Result<(), String> {
        // `Ffset` guards only `nil` (and `unbound`), not the whole constant set:
        // `t` and keywords have constant *value* cells but writable *function*
        // cells, so `(fset t (lambda ()))` is legal and returns the definition.
        if matches!(self.constant_symbol_name(sym).as_deref(), Some("nil")) {
            return Err("setting-constant: nil".to_string());
        }
        let id = match self.sym_handle(sym) {
            Some(id) => id,
            // `CHECK_SYMBOL`, which names the offender.
            None => return Err(self.signal_wrong_type("symbolp", sym)),
        };
        // A nil definition IS the empty cell: data.c `Ffboundp` is
        // `!NILP (XSYMBOL (symbol)->u.s.function)`, so `(fset 'f nil)` and
        // `fmakunbound` leave F unbound rather than bound to nil.
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.function = if el_truthy(&def) { Some(def) } else { None };
        }
        Ok(())
    }
    pub fn set_function(&mut self, name: &str, def: Value) {
        let v = self.intern(name);
        let _ = self.set_function_value(&v, def);
    }
    /// The symbol's function cell (what `symbol-function` returns), if any.
    pub fn function_cell(&self, sym: &Value) -> Option<Value> {
        match self.obj(sym) {
            Some(Obj::Symbol(s)) => s.function.clone(),
            _ => None,
        }
    }
    /// The function cell **as introspection sees it**: the real cell, or — for a
    /// compiler intrinsic that Emacs implements as an ordinary macro — the
    /// registered `(macro . FUNCTION)` stand-in.
    ///
    /// `when`/`unless` are lowered by name in `compiler.rs`, so they have no
    /// function cell at all and `(type-of (symbol-function 'when))` answered
    /// `symbol` where Emacs answers `cons`. The stand-in is deliberately kept
    /// OUT of the symbol's real function cell: putting it there would make
    /// `resolve_function` — and therefore `macroexpand_1` on the compile path —
    /// treat every `when` in the prelude as a macro call to run, losing the
    /// dedicated `compile_when` lowering. The expansion the stand-in produces is
    /// the same `subr.el` one [`expand_intrinsic_macro`] already reproduces.
    pub fn introspect_function_cell(&self, sym: &Value) -> Option<Value> {
        if let Some(cell) = self.function_cell(sym) {
            return Some(cell);
        }
        self.sym_handle(sym)
            .and_then(|id| self.intrinsic_macro_cells.get(&id))
            .cloned()
    }
    /// Register the `(macro . FUNCTION)` stand-in for a compiler intrinsic.
    pub fn set_intrinsic_macro_cell(&mut self, sym: &Value, cell: Value) {
        if let Some(id) = self.sym_handle(sym) {
            self.intrinsic_macro_cells.insert(id, cell);
        }
    }
    /// The `#<subr NAME>` object behind `v` when `v` designates a *special form* —
    /// either the symbol (`(funcall 'if …)`) or the subr itself
    /// (`(funcall (symbol-function 'if) …)`).
    ///
    /// A special form is fbound but not callable: Emacs's `funcall` refuses a subr
    /// whose `max_args` is `UNEVALLED` with `(invalid-function #<subr if>)`.
    pub fn special_form_object(&self, v: &Value) -> Option<Value> {
        if let Some(Obj::Subr { name, .. }) = self.obj(v) {
            return crate::builtins::is_special_form(name).then(|| v.clone());
        }
        let cell = self
            .sym_handle(v)
            .and_then(|id| self.intrinsic_macro_cells.get(&id))?;
        match self.obj(cell) {
            Some(Obj::Subr { name, .. }) if crate::builtins::is_special_form(name) => {
                Some(cell.clone())
            }
            _ => None,
        }
    }
    /// Signal `(invalid-function FUNCTION)` carrying FUNCTION as the *object*.
    /// A subr prints as `#<subr if>`, which no reader can turn back into the
    /// subr, so the datum has to travel out of band like `signal_wrong_type`'s.
    pub fn signal_invalid_function(&mut self, fun: &Value) -> String {
        let msg = format!("invalid-function: {}", self.print(fun, true));
        let sym = self.intern("invalid-function");
        let data = self.list_from(vec![fun.clone()]);
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        msg
    }
    /// The introspection side table (special-form and intrinsic-macro function
    /// cells), for serialization into the script cache.
    pub fn export_intrinsic_macro_cells(&self) -> Vec<(u32, Value)> {
        let mut out: Vec<(u32, Value)> = self
            .intrinsic_macro_cells
            .iter()
            .map(|(&id, v)| (id, v.clone()))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }
    /// Restore cells captured by [`Self::export_intrinsic_macro_cells`].
    ///
    /// Only entries the current `install` did not already provide are taken, so a
    /// stale cached special-form cell can never displace the live one.
    pub fn import_intrinsic_macro_cells(&mut self, cells: Vec<(u32, Value)>) {
        for (id, v) in cells {
            self.intrinsic_macro_cells.entry(id).or_insert(v);
        }
    }
    /// Look up an already-interned symbol by name without creating one
    /// (`intern-soft`); returns `None` if absent.
    pub fn find_symbol(&self, name: &str) -> Option<Value> {
        self.obarray.get(name).map(|&id| Value::Obj(id))
    }
    pub fn defsubr(&mut self, name: &str, min: usize, max: Option<usize>, f: SubrFn) {
        let subr = self.alloc(Obj::Subr {
            name: name.to_string(),
            min,
            max,
            f,
        });
        self.set_function(name, subr);
    }
    pub fn is_bound(&self, v: &Value) -> bool {
        match self.sym_handle(v) {
            Some(id0) => {
                let id = self.indirect_var(id0);
                matches!(self.arena.get(id as usize), Some(Obj::Symbol(s)) if s.value.is_some())
            }
            None => false,
        }
    }
    pub fn is_fbound(&self, v: &Value) -> bool {
        matches!(self.obj(v), Some(Obj::Symbol(s)) if s.function.is_some())
    }

    // ── dynamic binding ──
    pub fn specdepth(&self) -> usize {
        self.specstack.len()
    }
    pub fn specbind(&mut self, sym: &Value, val: Value) -> Result<(), String> {
        let id0 = self.sym_handle(sym).ok_or("cannot bind a non-symbol")?;
        let id = self.indirect_var(id0);
        let bi = self.cur_buf_idx();
        // eval.c `specbind`: `let` over a variable that HAS a local binding in
        // the current buffer rebinds that local (SPECPDL_LET_LOCAL). One that is
        // merely automatically buffer-local, with no local here yet, binds the
        // DEFAULT (SPECPDL_LET_DEFAULT), so every buffer without its own value —
        // including one made inside the `let` — sees the bound value:
        // `(let ((case-fold-search nil)) (with-temp-buffer case-fold-search))`.
        if self.buffers[bi].locals.contains_key(&id) {
            let old = self.buffers[bi].locals.get(&id).cloned();
            self.specstack.push(SpecEntry::Local(id, bi, old));
            self.buffers[bi].locals.insert(id, Some(val));
            return Ok(());
        }
        let old = if let Obj::Symbol(s) = &self.arena[id as usize] {
            s.value.clone()
        } else {
            None
        };
        self.specstack.push(SpecEntry::Global(id, bi, old));
        if let Obj::Symbol(s) = &mut self.arena[id as usize] {
            s.value = Some(val);
        }
        Ok(())
    }
    pub fn unbind_to(&mut self, depth: usize) {
        while self.specstack.len() > depth {
            match self.specstack.pop().unwrap() {
                SpecEntry::Global(id, _, old) => {
                    if let Obj::Symbol(s) = &mut self.arena[id as usize] {
                        s.value = old;
                    }
                }
                SpecEntry::Local(id, buf, old) => {
                    if let Some(b) = self.buffers.get_mut(buf) {
                        match old {
                            None => {
                                b.locals.shift_remove(&id);
                            }
                            Some(prev) => {
                                b.locals.insert(id, prev);
                            }
                        }
                    }
                }
            }
        }
    }
    // ── lexical scope management ──
    /// Open a lexical scope: record an unwind boundary (the current lexical
    /// head + specstack depth). No binding node is created yet — each
    /// `bind_here` conses one; `close_scope` restores the saved head, dropping
    /// every node bound within this scope.
    pub fn open_scope(&mut self) {
        self.frame_stack
            .push((self.lex.clone(), self.specstack.len()));
    }
    /// Open a scope whose bindings extend `env` (a closure's captured env):
    /// record the unwind boundary, then make `env` the active lexical head so
    /// subsequent `bind_here` calls cons the params onto it.
    pub fn open_scope_in(&mut self, env: Lex) {
        self.frame_stack
            .push((self.lex.clone(), self.specstack.len()));
        self.lex = env;
    }
    /// Pop the innermost scope: restore the prior lexical env and unwind any
    /// dynamic (special-var) bindings made within it.
    pub fn close_scope(&mut self) {
        if let Some((saved, depth)) = self.frame_stack.pop() {
            self.unbind_to(depth);
            self.lex = saved;
        }
    }
    /// Pop scopes until `frame_stack` is back to `target_len`. A non-local exit
    /// (`throw`/error) out of an inner `let` skips its `UNBIND`, leaking the
    /// Record the source line of a list form (keyed by its head-cons handle).
    /// Called by the reader as it builds each `(...)`. No-op for non-`Obj` forms.
    pub fn record_form_line(&mut self, form: &Value, line: u32) {
        if let Value::Obj(id) = form {
            self.form_lines.insert(*id, line);
        }
    }
    /// The recorded source line of a form, if the reader saw it as a list.
    pub fn form_line(&self, form: &Value) -> Option<u32> {
        match form {
            Value::Obj(id) => self.form_lines.get(id).copied(),
            _ => None,
        }
    }

    /// lexical scope; `run_closure` calls this to recover, so the caller's
    /// lexical environment isn't corrupted.
    pub fn unwind_scopes_to(&mut self, target_len: usize) {
        while self.frame_stack.len() > target_len {
            self.close_scope();
        }
    }
    pub fn scope_depth(&self) -> usize {
        self.frame_stack.len()
    }
    /// Bind `id` to `val` in the current scope — lexically, unless the symbol is
    /// special (`defvar`'d), in which case dynamically (saved on the specstack).
    ///
    /// Under `lexical-binding` nil (`Self::dynamic_binding`) *every* symbol takes
    /// the dynamic path, which is what makes a `lambda` made in that mode see the
    /// caller's bindings and not its birthplace's.
    pub fn bind_here(&mut self, id: u32, val: Value) {
        if self.dynamic_binding
            || self.is_special(id)
            || self.lex.as_ref().is_some_and(|s| s.declares_special(id))
        {
            let _ = self.specbind(&Value::Obj(id), val);
        } else {
            // Cons a fresh single-binding node onto the lexical chain. A later
            // same-name rebind conses another node in front (shadows it);
            // closures that captured the earlier head never see it.
            self.lex = Some(Rc::new(Scope::new(id, val, self.lex.take())));
        }
    }
    /// Bind a symbol value into the current scope (lexical/dynamic per special).
    pub fn bind_value(&mut self, symv: &Value, val: Value) {
        if let Some(id) = self.sym_handle(symv) {
            self.bind_here(id, val);
        }
    }
    /// Enter one elisp call frame, or `Err` with Emacs's `excessive-lisp-nesting`
    /// when `max-lisp-eval-depth` is already reached.
    ///
    /// Emacs's eval.c raises this *before* the native stack runs out, so runaway
    /// recursion is a catchable signal — `(condition-case e … (error e))` yields
    /// `(excessive-lisp-nesting 1601)`. elisprs previously had no limit at all
    /// and simply aborted the process with `fatal runtime error: stack
    /// overflow`, which nothing can catch and which loses the rest of the
    /// session. The limit is read from the variable on every call so a `let`
    /// around it takes effect (it is `defvar`'d, so the binding is on the
    /// specstack and lives in the global value cell — an array index, not a
    /// scope walk).
    pub fn enter_eval_frame(&mut self) -> Result<(), String> {
        let sym = match self.max_depth_sym {
            Some(s) => s,
            None => {
                let s = self.intern("max-lisp-eval-depth");
                let h = self.sym_handle(&s);
                self.max_depth_sym = h;
                match h {
                    Some(h) => h,
                    None => {
                        self.eval_depth += 1;
                        return Ok(());
                    }
                }
            }
        };
        let limit = match &self.arena[sym as usize] {
            Obj::Symbol(s) => match s.value {
                // eval.c clamps the variable up to a floor of 100, so a smaller
                // value cannot lock the session out of running anything:
                // `(let ((max-lisp-eval-depth 5)) …)` still signals at 101.
                Some(Value::Int(n)) => (n.max(100)) as usize,
                _ => usize::MAX,
            },
            _ => usize::MAX,
        };
        if self.eval_depth >= limit {
            return Err(format!("excessive-lisp-nesting: {}", self.eval_depth + 1));
        }
        self.eval_depth += 1;
        Ok(())
    }
    /// Leave one elisp call frame (paired with [`Self::enter_eval_frame`]).
    pub fn leave_eval_frame(&mut self) {
        self.eval_depth = self.eval_depth.saturating_sub(1);
    }

    /// Instantiate a closure from a compile-time template, capturing the current
    /// lexical environment. Templates are stored with `env: None`.
    ///
    /// Under dynamic binding (`lexical-binding` nil — see `Self::dynamic_binding`)
    /// nothing is captured: Emacs's `eval` returns the `lambda` form itself, whose
    /// free variables are looked up in the symbols' value cells when it is *called*.
    /// The instance records the mode so its body and parameters run dynamically too,
    /// however far from the `eval` it is finally funcalled.
    pub fn instantiate_closure(&mut self, template: &Value) -> Value {
        if let Some(Obj::Closure {
            params,
            body,
            is_macro,
            src,
            ..
        }) = self.obj(template)
        {
            let (params, body, is_macro, src) =
                (params.clone(), body.clone(), *is_macro, src.clone());
            let dynamic = self.dynamic_binding;
            let template_id = match template {
                Value::Obj(id) => *id,
                _ => u32::MAX,
            };
            let env = if dynamic {
                None
            } else {
                self.trim_lex(template_id, &src)
            };
            return self.alloc(Obj::Closure {
                params,
                body,
                is_macro,
                env,
                dynamic,
                src,
            });
        }
        template.clone()
    }

    // ── OClosure seam (oclosure.el's C primitives) ──
    // These implement the host-specific primitives `oclosure.el` builds on. In
    // Emacs they poke at an interpreted-function's `aref` slots; elisprs closures
    // are compiled (a `Chunk` + captured env), so the seam instead attaches a
    // type + slot-name list (side table) and reads/writes slot values in the
    // closure's captured lexical env by symbol. The observable oclosure API
    // (define / lambda / accessors / `oclosure-type`) matches Emacs exactly.

    /// The lexical environment a closure created from `template` captures:
    /// the bindings in force, pruned to the ones its body actually references.
    ///
    /// Emacs does this in `cconv-make-interpreted-closure` (cconv.el), whose own
    /// doc says why: "reduce ENV to the part actually used by the function, so we
    /// are closer to the ideal of 'safe for space'. In practice it has two
    /// benefits: it makes closures a bit more predictable and human-readable, and
    /// more importantly it avoids accidentally including values that we cannot
    /// print `read'ably". It is observable — `(let ((n 1) (m 2)) (lambda () n))`
    /// prints `#[nil (n) ((n . 1))]`, not `((m . 2) (n . 1))` — and it changes
    /// `equal` on closures, which compares the captured environment.
    ///
    /// Three details are load-bearing:
    ///
    /// - The surviving bindings keep the ENVIRONMENT's order, not the order the
    ///   body mentions them in: `(let ((a 1) (b 2) (c 3)) (lambda () (list a c)))`
    ///   and `… (list c a)` both close over `((c . 3) (a . 1))`.
    /// - Only the INNERMOST binding of a shadowed name survives, because Emacs's
    ///   `assq` stops at the first match.
    /// - The kept nodes SHARE their value cells with the enclosing chain (see
    ///   [`Scope::val`]), so `setq` still crosses the closure boundary in both
    ///   directions.
    ///
    /// The free-variable set is computed once per closure TEMPLATE and cached:
    /// a `lambda` inside a loop instantiates a fresh closure per iteration off
    /// one template, and re-walking its source every time would put an O(body)
    /// cost on every evaluation of the `lambda` form.
    fn trim_lex(&mut self, template_id: u32, src: &Rc<ClosureSrc>) -> Lex {
        // cconv.el skips the analysis when the environment has no lexical
        // binding (`(null lexvars)`), keeping it — local special declarations
        // included — exactly as it is.
        if !self.lex.as_ref()?.has_bindings() {
            return self.lex.clone();
        }
        let free = match self.closure_free.get(&template_id) {
            Some(f) => Rc::clone(f),
            None => {
                let f = Rc::new(crate::freevars::free_vars(self, &src.arglist, &src.body));
                if template_id != u32::MAX {
                    self.closure_free.insert(template_id, Rc::clone(&f));
                }
                f
            }
        };
        let mut kept: Vec<(u32, Rc<RefCell<Value>>)> = Vec::new();
        let mut declared: Vec<u32> = Vec::new();
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut cur = self.lex.clone();
        while let Some(scope) = cur {
            let sym = scope.sym_handle();
            if scope.is_declaration() {
                declared.push(sym);
            } else if free.contains(&sym) && seen.insert(sym) {
                kept.push((sym, scope.value_cell()));
            }
            cur = scope.parent_lex();
        }
        // `newenv` is `(nconc LEXICAL-CAPTURES DYNS)`: the declarations kept are
        // the ones the body `let`-binds (`cconv--dynbindings`), after the
        // captured bindings.
        let dyns: Vec<u32> = if declared.is_empty() {
            Vec::new()
        } else {
            crate::freevars::let_bound_vars(self, &src.arglist, &src.body)
                .into_iter()
                .filter(|s| declared.contains(s))
                .collect()
        };
        // Re-link from the outermost in so the head stays the innermost binding.
        let mut env: Lex = None;
        for &sym in dyns.iter().rev() {
            env = Some(Rc::new(Scope::declaration(sym, env)));
        }
        for (sym, cell) in kept.into_iter().rev() {
            env = Some(Rc::new(Scope::sharing(sym, cell, env)));
        }
        env
    }

    /// True if `v` is a closure (`closurep`).
    pub fn is_closure(&self, v: &Value) -> bool {
        matches!(self.obj(v), Some(Obj::Closure { .. }))
    }

    /// Mark closure `v` as an OClosure of type `ty` with the given ordered slot
    /// symbols (`oclosure--fix-type`). No-op if `v` is not a closure.
    pub fn oclosure_set_meta(&mut self, v: &Value, ty: u32, slots: Vec<u32>) {
        if let Value::Obj(id) = v {
            if matches!(self.arena.get(*id as usize), Some(Obj::Closure { .. })) {
                self.oclosure_meta.insert(*id, OClosureMeta { ty, slots });
            }
        }
    }

    /// The type symbol handle of OClosure `v`, or `None` (`oclosure-type`).
    pub fn oclosure_type_of(&self, v: &Value) -> Option<u32> {
        match v {
            Value::Obj(id) if self.is_closure(v) => self.oclosure_meta.get(id).map(|m| m.ty),
            _ => None,
        }
    }

    /// The parts of a closure that Emacs's `equal` compares.
    ///
    /// An interpreted closure in Emacs IS its `#[ARGLIST BODY ENV]` structure,
    /// and `equal` descends into it like any other vector-like — which is why
    /// `(equal (lambda () 1) (lambda () 1))` answers t there. Returned as
    /// `(is_macro, dynamic, arglist, body, captures)`; `captures` is the lexical
    /// chain innermost-first as `(symbol-handle, value)`.
    pub fn closure_parts(&self, v: &Value) -> Option<ClosureParts> {
        match self.obj(v) {
            Some(Obj::Closure {
                is_macro,
                dynamic,
                src,
                env,
                ..
            }) => {
                let mut captures = Vec::new();
                let mut cur = env.clone();
                while let Some(scope) = cur {
                    let val = (!scope.is_declaration()).then(|| scope.value());
                    captures.push((scope.sym_handle(), val));
                    cur = scope.parent_lex();
                }
                Some((
                    *is_macro,
                    *dynamic,
                    src.arglist.clone(),
                    src.body.clone(),
                    captures,
                ))
            }
            _ => None,
        }
    }

    /// The slots of an interpreted closure as eval.c `make-interpreted-closure`
    /// lays them out: ARGS, BODY, ENV, nil, DOCSTRING, INTERACTIVE-SPEC, cut
    /// after the last one present (3, 5 or 6 slots). `None` when V is not a
    /// closure.
    pub fn closure_slots(&mut self, v: &Value) -> Option<Vec<Value>> {
        let (dynamic, src, env) = match self.obj(v) {
            Some(Obj::Closure {
                dynamic, src, env, ..
            }) => (*dynamic, src.clone(), env.clone()),
            _ => return None,
        };
        let slots = src.slots(self);
        let body = self.list_from(slots.body);
        let env = if dynamic {
            Value::Undef
        } else {
            let mut cells = Vec::new();
            let only_declarations = env.as_ref().is_some_and(|s| !s.has_bindings());
            let mut cur = env;
            while let Some(scope) = cur {
                let name = Value::Obj(scope.sym_handle());
                if scope.is_declaration() {
                    cells.push(name);
                } else {
                    cells.push(self.cons(name, scope.value()));
                }
                cur = scope.parent_lex();
            }
            // An environment of declarations only was kept whole, down to the
            // `t` that ends every lexical environment.
            if cells.is_empty() || only_declarations {
                cells.push(Value::Bool(true));
            }
            self.list_from(cells)
        };
        let mut out = vec![src.arglist.clone(), body, env];
        if slots.doc.is_some() || slots.iform.is_some() {
            out.push(Value::Undef);
            out.push(slots.doc.unwrap_or(Value::Undef));
        }
        if let Some(iform) = slots.iform {
            let spec = self.list_vec(&iform).unwrap_or_default();
            let value = if spec.len() <= 2 {
                spec.get(1).cloned().unwrap_or(Value::Undef)
            } else {
                let modes = self.list_from(spec[2..].to_vec());
                self.alloc(Obj::Vector(vec![spec[1].clone(), modes]))
            };
            out.push(value);
        }
        Some(out)
    }

    /// Clone a closure's captured env (for slot access), or `None`.
    fn closure_env(&self, v: &Value) -> Option<Lex> {
        match self.obj(v) {
            Some(Obj::Closure { env, .. }) => Some(env.clone()),
            _ => None,
        }
    }

    /// Read slot `index` of OClosure `v` (`oclosure--get`): look up the slot
    /// symbol in the closure's captured env.
    pub fn oclosure_get(&self, v: &Value, index: usize) -> Option<Value> {
        let id = match v {
            Value::Obj(id) => *id,
            _ => return None,
        };
        let sym = *self.oclosure_meta.get(&id)?.slots.get(index)?;
        let env = self.closure_env(v)?;
        env.as_ref().and_then(|h| h.lookup(sym))
    }

    /// Write slot `index` of OClosure `v` (`oclosure--set`): mutate the slot
    /// symbol's cell in the closure's captured env. Returns false if not found.
    pub fn oclosure_set(&self, v: &Value, index: usize, val: &Value) -> bool {
        let id = match v {
            Value::Obj(id) => *id,
            _ => return false,
        };
        let sym = match self.oclosure_meta.get(&id).and_then(|m| m.slots.get(index)) {
            Some(s) => *s,
            None => return false,
        };
        match self.closure_env(v).flatten() {
            Some(head) => head.set(sym, val),
            None => false,
        }
    }

    /// The symbol in the function cell of the symbol `v`, if it is an alias.
    fn function_alias(&self, v: &Value) -> Option<Value> {
        let Some(Obj::Symbol(s)) = self.obj(v) else {
            return None;
        };
        let target = s.function.as_ref()?;
        matches!(self.obj(target), Some(Obj::Symbol(_))).then(|| target.clone())
    }

    /// The name of the symbol in the car of `form`, if `form` is a cons with one.
    fn car_name(&self, form: &Value) -> Option<String> {
        match self.obj(form) {
            Some(Obj::Cons(car, _)) => self.sym_name(car),
            _ => None,
        }
    }

    /// Give the freshly made closure `clo` the docstring `doc`.
    pub fn set_closure_doc(&mut self, clo: &Value, doc: Value) {
        let Value::Obj(id) = clo else { return };
        if let Some(Obj::Closure { src, .. }) = self.arena.get_mut(*id as usize) {
            let with_doc = |body: &[Value]| [std::slice::from_ref(&doc), body].concat();
            *src = Rc::new(ClosureSrc {
                arglist: src.arglist.clone(),
                body: with_doc(&src.body),
                raw_body: src.raw_body.as_deref().map(with_doc),
            });
        }
    }

    /// Functional copy of OClosure `src` (`oclosure--copy`): a new closure with the
    /// same code + type, whose first `args.len()` slots take the new values and
    /// whose remaining slots keep `src`'s values. Fresh slot bindings are prepended
    /// to `src`'s env so they shadow the originals (the copy's body reads the new
    /// values). Returns `None` if `src` is not an OClosure closure.
    pub fn oclosure_copy(&mut self, src: &Value, args: &[Value]) -> Option<Value> {
        let id = match src {
            Value::Obj(id) => *id,
            _ => return None,
        };
        let slots = self.oclosure_meta.get(&id)?.slots.clone();
        let ty = self.oclosure_meta.get(&id)?.ty;
        let (params, body, is_macro, base_env, csrc, dynamic) = match self.obj(src) {
            Some(Obj::Closure {
                params,
                body,
                is_macro,
                env,
                src: csrc,
                dynamic,
            }) => (
                params.clone(),
                body.clone(),
                *is_macro,
                env.clone(),
                csrc.clone(),
                *dynamic,
            ),
            _ => return None,
        };
        // New value for each slot: the passed arg, else the original slot value.
        let mut vals: Vec<Value> = Vec::with_capacity(slots.len());
        for (k, &sym) in slots.iter().enumerate() {
            let v = if k < args.len() {
                args[k].clone()
            } else {
                base_env
                    .as_ref()
                    .and_then(|h| h.lookup(sym))
                    .unwrap_or(Value::Undef)
            };
            vals.push(v);
        }
        // Prepend in reverse so slot[0] ends up frontmost (found first on lookup).
        let mut env = base_env;
        for (k, &sym) in slots.iter().enumerate().rev() {
            env = Some(Rc::new(Scope::new(sym, vals[k].clone(), env.take())));
        }
        let newv = self.alloc(Obj::Closure {
            params,
            body,
            is_macro,
            env,
            dynamic,
            src: csrc,
        });
        if let Value::Obj(nid) = newv {
            self.oclosure_meta.insert(nid, OClosureMeta { ty, slots });
        }
        Some(newv)
    }

    // ── AOT heap image ──
    /// Serialize the user/prelude heap (arena ≥ `builtin_count`) for embedding
    /// into an AOT object. Builtins are excluded — they are re-created by
    /// `install` in the AOT-runtime host, at the same handles.
    pub fn export_heap_image(&self) -> Vec<SerObj> {
        self.arena[self.builtin_count..]
            .iter()
            .enumerate()
            .map(|(off, o)| match o {
                Obj::Cons(a, b) => SerObj::Cons(a.clone(), b.clone()),
                Obj::Symbol(s) => SerObj::Symbol {
                    name: s.name.clone(),
                    value: s.value.clone(),
                    function: s.function.clone(),
                    special: s.special,
                    buffer_local_auto: s.buffer_local_auto,
                    alias_of: s.alias_of,
                    interned: self.symbol_is_interned(s, (self.builtin_count + off) as u32),
                },
                Obj::Vector(v) => SerObj::Vector(v.clone()),
                Obj::Record(v) => SerObj::Record(v.clone()),
                Obj::BoolVector(v) => SerObj::BoolVector(v.clone()),
                Obj::Str(s) => SerObj::Str(s.to_string()),
                Obj::Bignum(b) => SerObj::Bignum(b.clone()),
                Obj::HashTable(t) => SerObj::HashTable {
                    test: t.test,
                    slots: t.slots.clone(),
                    free: t.free.clone(),
                    size: t.size,
                    weakness: t.weakness.clone(),
                    user_test: t.user_test.clone(),
                },
                Obj::CharTable(t) => SerObj::CharTable {
                    subtype: t.subtype.clone(),
                    default: t.default.clone(),
                    parent: t.parent.clone(),
                    extra: t.extra.clone(),
                    contents: t.flatten(),
                    ascii: match &t.ascii {
                        CtAscii::Val(v) => Some(v.clone()),
                        CtAscii::Tree => None,
                    },
                },
                Obj::Obarray(d) if !d.global => SerObj::Obarray(d.entries()),
                // Buffer/marker objects are runtime-only (created after prelude
                // load) and never appear in a compiled/AOT heap image;
                // emit a harmless placeholder so the match stays exhaustive.
                Obj::Buffer(_)
                | Obj::Marker(_)
                | Obj::Overlay(_)
                | Obj::Window(_)
                | Obj::Frame(_)
                | Obj::WindowConfig(_)
                | Obj::Finalizer(_)
                | Obj::Obarray(_) => SerObj::Symbol {
                    name: "--unexpected-runtime-obj--".to_string(),
                    value: None,
                    function: None,
                    special: false,
                    buffer_local_auto: false,
                    alias_of: None,
                    interned: false,
                },
                Obj::Closure {
                    params,
                    body,
                    is_macro,
                    env,
                    dynamic,
                    src,
                } => SerObj::Closure {
                    required: params.required.clone(),
                    optional: params.optional.clone(),
                    rest: params.rest,
                    body: (**body).clone(),
                    is_macro: *is_macro,
                    env: self.flatten_lex(env),
                    dynamic: *dynamic,
                    arglist: src.arglist.clone(),
                    src_body: src.body.clone(),
                },
                // No Subr ever lives in the user range (only `install` makes them).
                Obj::Subr { .. } => SerObj::Symbol {
                    name: "--unexpected-subr--".to_string(),
                    value: None,
                    function: None,
                    special: false,
                    buffer_local_auto: false,
                    alias_of: None,
                    interned: false,
                },
            })
            .collect()
    }
    pub fn builtin_count(&self) -> usize {
        self.builtin_count
    }
    pub fn set_prelude_end(&mut self, end: usize) {
        self.prelude_end = end;
    }
    /// Whether `v` is an object the prelude created (see `prelude_end`).
    pub fn is_prelude_object(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(id) if (*id as usize) >= self.builtin_count && (*id as usize) < self.prelude_end)
    }
    /// The captured lexical environment as Emacs prints it in a closure: an alist
    /// of the captured bindings, newest first, or `(t)` when nothing is captured
    /// (`t` is Emacs's marker that the closure is lexically bound).
    fn captured_alist(&self, env: &Lex, readable: bool, depth: usize) -> String {
        let mut cells = Vec::new();
        let only_declarations = env.as_ref().is_some_and(|s| !s.has_bindings());
        let mut cur = env.clone();
        while let Some(scope) = cur {
            let name = match self.arena.get(scope.sym_handle() as usize) {
                Some(Obj::Symbol(s)) => s.name.clone(),
                _ => break,
            };
            if scope.is_declaration() {
                cells.push(name);
            } else {
                let val = self.print_inner(&scope.value(), readable, depth + 1);
                cells.push(format!("({name} . {val})"));
            }
            cur = scope.parent_lex();
        }
        // An environment of declarations only was kept whole (cconv.el's
        // `(null lexvars)` case), down to the `t` that ends it.
        if only_declarations {
            cells.push("t".to_string());
        }
        if cells.is_empty() {
            "(t)".to_string()
        } else {
            format!("({})", cells.join(" "))
        }
    }

    /// Whether the global obarray maps this symbol's name to *this* handle — i.e.
    /// the symbol is interned, not a `make-symbol` result, a lambda parameter, or
    /// a macro-local binding that merely shares a name with something interned.
    fn symbol_is_interned(&self, s: &SymbolData, id: u32) -> bool {
        self.obarray.get(&s.name) == Some(&id)
    }

    /// Mark the macro-expand + lower phase of a top-level form. Returns the
    /// previous setting, which the caller restores — `load` and `eval` nest.
    pub fn set_compiling_form(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.compiling_form, on)
    }

    /// Start watching what expanding and lowering one top-level form changes.
    /// See [`crate::effects`].
    pub(crate) fn begin_expansion(&mut self) -> ExpansionStart {
        self.arena.begin_journal();
        ExpansionStart {
            match_data: self.match_data.clone(),
            current: self.current,
            buffers: self.buffers.iter().map(BufferMark::of).collect(),
        }
    }

    /// Stop watching, and report what changed since `start`.
    pub(crate) fn end_expansion(&mut self, start: ExpansionStart) -> Expansion {
        let Expansion::Replayable(mut replay) = self.arena.end_journal() else {
            return Expansion::Effectful;
        };
        let buffers_changed = self.current != start.current
            || start
                .buffers
                .iter()
                .zip(&self.buffers)
                .any(|(mark, b)| !mark.matches(b))
            || self.buffers[start.buffers.len()..]
                .iter()
                .any(|b| b.name.is_some());
        let match_data_changed = self.match_data != start.match_data;
        // A match in a buffer the expander made cannot be carried over: a hit
        // does not make that buffer.
        let match_in_new_buffer = self
            .match_data
            .as_ref()
            .and_then(|m| m.buffer)
            .is_some_and(|b| b >= start.buffers.len());
        if buffers_changed || (match_data_changed && match_in_new_buffer) {
            return Expansion::Effectful;
        }
        if match_data_changed {
            replay.match_data = self.match_data.clone();
        }
        Expansion::Replayable(replay)
    }

    /// Apply what expanding a form did, on a cache hit that skips expanding it.
    pub(crate) fn replay_expansion(&mut self, replay: crate::effects::Replay) {
        for id in replay.special {
            if let Obj::Symbol(s) = &mut self.arena[id as usize] {
                s.special = true;
            }
        }
        for (id, value) in replay.values {
            if let Obj::Symbol(s) = &mut self.arena[id as usize] {
                s.value = Some(value);
            }
        }
        if replay.match_data.is_some() {
            self.match_data = replay.match_data;
        }
    }

    /// A closure that predates the expansion being watched is about to run: a
    /// `setq` in it can change the bindings it captured.
    fn watch_captured_env(&mut self, object: &Value, env: &Lex) {
        let Value::Obj(id) = object else { return };
        if !self.arena.journals(*id) {
            return;
        }
        let mut cur = env.clone();
        while let Some(scope) = cur {
            if !scope.is_declaration() {
                self.arena.watch_cell(scope.value_cell());
            }
            cur = scope.parent_lex();
        }
    }

    /// Whether the symbol at `id` was interned while compiling. See
    /// [`Self::compile_interned`].
    fn interned_at_compile_time(&self, id: u32) -> bool {
        self.compile_interned.contains(&id)
    }

    /// A fingerprint of the builtin object layout: the ordered names of every
    /// interned builtin symbol. Compiled chunks bake in builtin arena handles, so
    /// adding / removing / reordering subrs must invalidate the on-disk bytecode
    /// cache; folding this into the cache key makes that automatic (see
    /// `cache::schema_key`).
    pub fn builtin_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.builtin_count.hash(&mut hasher);
        for obj in &self.arena[..self.builtin_count] {
            if let Obj::Symbol(s) = obj {
                s.name.hash(&mut hasher);
            }
        }
        hasher.finish()
    }
    /// True if `name`'s function cell still holds its original primitive subr
    /// (not redefined by the user). The compiler only lowers `+`/`<`/… to native
    /// fusevm ops when this holds, so a user `(defun + …)` keeps host semantics.
    /// The subr in `name`'s function cell, or None when the cell holds anything
    /// else (a closure, an advice oclosure, nothing). The compiler loads this
    /// *value* — rather than the symbol — for the primitives Emacs's byte
    /// compiler open-codes, so a call from the prelude reaches the primitive
    /// even after `advice-add` has replaced the symbol's cell.
    pub fn primitive_fn_value(&self, name: &str) -> Option<Value> {
        let f = self
            .obarray
            .get(name)
            .and_then(|&id| self.arena.get(id as usize))
            .and_then(|o| match o {
                Obj::Symbol(s) => s.function.clone(),
                _ => None,
            })?;
        matches!(self.obj(&f), Some(Obj::Subr { .. })).then_some(f)
    }
    pub fn is_primitive_fn(&self, name: &str) -> bool {
        self.obarray
            .get(name)
            .and_then(|&id| self.arena.get(id as usize))
            .and_then(|o| match o {
                Obj::Symbol(s) => s.function.clone(),
                _ => None,
            })
            .map(|f| matches!(self.obj(&f), Some(Obj::Subr { .. })))
            .unwrap_or(false)
    }
    pub fn arena_len(&self) -> usize {
        self.arena.len()
    }
    /// Snapshot the value cells of symbols in `[start, end)` (used to capture the
    /// post-prelude baseline before running a user script for the cache).
    /// A scope chain as `(symbol-handle, value)` pairs, innermost first; a
    /// local special declaration has no value.
    pub fn flatten_lex(&self, env: &Lex) -> Vec<(u32, Option<Value>)> {
        let mut out = Vec::new();
        let mut cur = env.clone();
        while let Some(scope) = cur {
            let val = (!scope.is_declaration()).then(|| scope.value());
            out.push((scope.sym_handle(), val));
            cur = scope.parent_lex();
        }
        out
    }

    /// Rebuild a scope chain from [`Self::flatten_lex`]'s output.
    pub fn rebuild_lex(&self, pairs: Vec<(u32, Option<Value>)>) -> Lex {
        let mut env: Lex = None;
        // Innermost first on the way out, so re-link from the outermost in.
        for (sym, val) in pairs.into_iter().rev() {
            env = Some(Rc::new(match val {
                Some(val) => Scope::new(sym, val, env),
                None => Scope::declaration(sym, env),
            }));
        }
        env
    }

    /// One heap object in its serializable form. `id` is its arena handle (needed
    /// to decide whether a symbol owns its name in the obarray).
    fn ser_obj(&self, o: &Obj, id: u32) -> SerObj {
        match o {
            Obj::Bignum(b) => SerObj::Bignum(b.clone()),
            Obj::Symbol(s) => SerObj::Symbol {
                name: s.name.clone(),
                value: s.value.clone(),
                function: s.function.clone(),
                special: s.special,
                buffer_local_auto: s.buffer_local_auto,
                alias_of: s.alias_of,
                interned: self.symbol_is_interned(s, id),
            },
            Obj::Cons(a, b) => SerObj::Cons(a.clone(), b.clone()),
            Obj::Vector(v) => SerObj::Vector(v.clone()),
            Obj::Record(v) => SerObj::Record(v.clone()),
            Obj::BoolVector(v) => SerObj::BoolVector(v.clone()),
            Obj::Str(s) => SerObj::Str(s.to_string()),
            Obj::HashTable(t) => SerObj::HashTable {
                test: t.test,
                slots: t.slots.clone(),
                free: t.free.clone(),
                size: t.size,
                weakness: t.weakness.clone(),
                user_test: t.user_test.clone(),
            },
            Obj::CharTable(t) => SerObj::CharTable {
                subtype: t.subtype.clone(),
                default: t.default.clone(),
                parent: t.parent.clone(),
                extra: t.extra.clone(),
                contents: t.flatten(),
                ascii: match &t.ascii {
                    CtAscii::Val(v) => Some(v.clone()),
                    CtAscii::Tree => None,
                },
            },
            Obj::Closure {
                params,
                body,
                is_macro,
                env,
                dynamic,
                src,
            } => SerObj::Closure {
                required: params.required.clone(),
                optional: params.optional.clone(),
                rest: params.rest,
                body: (**body).clone(),
                is_macro: *is_macro,
                env: self.flatten_lex(env),
                dynamic: *dynamic,
                arglist: src.arglist.clone(),
                src_body: src.body.clone(),
            },
            Obj::Obarray(d) if !d.global => SerObj::Obarray(d.entries()),
            // Runtime-only objects (and subrs, which `install` recreates): a
            // placeholder keeps the arena indices aligned.
            Obj::Subr { .. }
            | Obj::Buffer(_)
            | Obj::Marker(_)
            | Obj::Overlay(_)
            | Obj::Window(_)
            | Obj::Frame(_)
            | Obj::WindowConfig(_)
            | Obj::Finalizer(_)
            | Obj::Obarray(_) => SerObj::Symbol {
                name: "--unexpected-runtime-obj--".to_string(),
                value: None,
                function: None,
                special: false,
                buffer_local_auto: false,
                alias_of: None,
                interned: false,
            },
        }
    }

    /// Serialize an arena range exactly as it stands. Taken right after the
    /// prelude, this is the clean state the cached chunks expect to replay onto.
    pub fn export_heap_range(&self, start: usize, end: usize) -> Vec<SerObj> {
        self.arena[start..end]
            .iter()
            .enumerate()
            .map(|(off, o)| self.ser_obj(o, (start + off) as u32))
            .collect()
    }

    /// The cells the prelude installed on symbols that already existed when
    /// `builtins::install` finished — the arena's `[0, builtin_count)` prefix.
    ///
    /// `export_heap_range` starts AT `builtin_count`, because a builtin object is
    /// rebuilt by `install` on every run and re-importing one would be wrong (an
    /// `Obj::Subr` has a function pointer and does not survive `SerObj` at all).
    /// But the prelude *writes* to symbols in that prefix, and those writes were
    /// silently dropped from every heap image:
    ///
    /// ```text
    ///   elisp probe.el   # cold: (macrop 'save-current-buffer) => t
    ///   elisp probe.el   # warm: (macrop 'save-current-buffer) => nil
    /// ```
    ///
    /// and the warm run then could not compile a `save-current-buffer` form at
    /// all, because the macro that lowers it was gone. `install` is
    /// deterministic, so the prefix's *objects* are identical on both runs and
    /// only their cells need carrying — which is what this exports and
    /// [`Self::import_builtin_cells`] applies.
    pub fn export_builtin_cells(&self) -> Vec<Option<SymbolBaseline>> {
        self.snapshot_values(0, self.builtin_count)
    }

    /// Apply an [`Self::export_builtin_cells`] snapshot. Indices beyond this
    /// build's builtin prefix are ignored: a shard from a binary with a
    /// different builtin set is already rejected by the schema key, and
    /// tolerating a short or long vector here costs nothing.
    pub fn import_builtin_cells(&mut self, cells: Vec<Option<SymbolBaseline>>) {
        for (i, cell) in cells.into_iter().enumerate() {
            let (Some(cell), Some(Obj::Symbol(sym))) = (cell, self.arena.get_mut(i)) else {
                continue;
            };
            sym.value = cell.value;
            sym.function = cell.function;
            sym.buffer_local_auto = cell.buffer_local_auto;
            sym.alias_of = cell.alias_of;
        }
    }

    /// The per-buffer state the prelude builds outside the arena: the
    /// always-local slot registry and every buffer's local bindings
    /// (`default-directory`, `major-mode`, the syntax table, ...).
    ///
    /// A cache hit skips the prelude, so without this a warm run starts with
    /// `default-directory` unbound in the initial buffer where a cold run has
    /// the working directory (`(expand-file-name "a")` then signals
    /// `(wrong-type-argument arrayp nil)`). Values are arena handles, valid
    /// because the image is imported into an arena of the same length.
    pub fn export_buffer_state(&self) -> BufferState {
        BufferState {
            always_local: self.always_local.clone(),
            locals: self
                .buffers
                .iter()
                .map(|b| {
                    // In binding order: `buffer-local-variables` reports it.
                    b.locals
                        .iter()
                        .map(|(k, v)| (*k, v.clone()))
                        .collect::<Vec<_>>()
                })
                .collect(),
        }
    }

    /// Apply an [`Self::export_buffer_state`] snapshot. Buffers past this
    /// host's own are ignored, as in [`Self::import_builtin_cells`].
    pub fn import_buffer_state(&mut self, state: BufferState) {
        self.always_local = state.always_local;
        for (b, locals) in self.buffers.iter_mut().zip(state.locals) {
            b.locals = locals.into_iter().collect();
        }
    }

    pub fn snapshot_values(&self, start: usize, end: usize) -> Vec<Option<SymbolBaseline>> {
        (start..end)
            .map(|i| match self.arena.get(i) {
                Some(Obj::Symbol(s)) => Some(SymbolBaseline {
                    value: s.value.clone(),
                    function: s.function.clone(),
                    buffer_local_auto: s.buffer_local_auto,
                    alias_of: s.alias_of,
                }),
                _ => None,
            })
            .collect()
    }
    /// The part of a clean heap image this FILE owns: `arena[prelude_end..]`,
    /// with every run-time mutation cleared.
    ///
    /// The other part — `arena[builtin_count, prelude_end)` — is
    /// [`Self::export_heap_range`] taken before the file ran, and is the same
    /// bytes for every file compiled by this binary against this prelude. It is
    /// therefore stored once per shard rather than once per entry (`cache.rs`
    /// shard format v13); the full image a cache hit replays is that base
    /// followed by this tail, concatenated in `cache::get`.
    pub fn export_heap_tail_clean(&self, prelude_end: usize) -> Vec<SerObj> {
        // The image a cache hit replays onto must be the heap as it stood BEFORE
        // this file ran, because the cached chunks re-apply every effect the file
        // had. Exporting the post-run heap double-applies them:
        //
        //   - a prelude object the file mutated comes back already mutated. The
        //     symbol-plist table is the visible case — `(get 'g 'custom-group)`
        //     returned the previous run's entries, and the replay appended to
        //     them again.
        //   - an order-dependent symbol flag changes the result outright: a
        //     `make-variable-buffer-local` left `buffer_local_auto` set, so
        //     replaying the file's own `(defvar bl-y nil)` created a buffer-local
        //     binding the cold run never had.
        //
        // So: prelude objects come from the snapshot taken before the run, and
        // objects the file itself created are cleared of everything: what the
        // chunks set at run time they set again, and what expanding or lowering
        // a form set (`special` among it) is replayed form by form
        // (`crate::effects`), so it is not there before the form that sets it.
        let mut out: Vec<SerObj> = Vec::with_capacity(self.arena.len() - prelude_end);
        for (off, o) in self.arena[prelude_end..].iter().enumerate() {
            let id = (prelude_end + off) as u32;
            let ser = match o {
                Obj::Symbol(s) => SerObj::Symbol {
                    name: s.name.clone(),
                    value: None,
                    function: None,
                    special: s.special && s.name.starts_with(':'),
                    buffer_local_auto: false,
                    alias_of: None,
                    // NOT `symbol_is_interned`: a symbol the RUN interned is not
                    // part of the file, and re-claiming its name on every later
                    // hit leaks one invocation's data into the next.
                    interned: self.symbol_is_interned(s, id) && self.interned_at_compile_time(id),
                },
                other => self.ser_obj(other, id),
            };
            out.push(ser);
        }
        out
    }
    /// Rebuild the user/prelude heap from an image. Must be called on a fresh
    /// host (arena == builtins only) so handles line up with compile time.
    pub fn import_heap_image(&mut self, image: Vec<SerObj>) {
        for ser in image {
            let id = self.arena.len() as u32;
            let obj = match ser {
                SerObj::Cons(a, b) => Obj::Cons(a, b),
                SerObj::Bignum(b) => Obj::Bignum(b),
                SerObj::Symbol {
                    name,
                    value,
                    function,
                    special,
                    buffer_local_auto,
                    alias_of,
                    interned,
                } => {
                    // Only a symbol that *was* the global binding for its name may
                    // claim that name again. Re-interning an uninterned symbol
                    // here would shadow a builtin of the same name with a copy
                    // that has no function cell.
                    if interned {
                        self.obarray.insert(name.clone(), id);
                    }
                    Obj::Symbol(SymbolData {
                        name,
                        value,
                        function,
                        special,
                        buffer_local_auto,
                        alias_of,
                    })
                }
                SerObj::Vector(v) => Obj::Vector(v),
                SerObj::Record(v) => Obj::Record(v),
                SerObj::BoolVector(v) => Obj::BoolVector(v),
                SerObj::Obarray(symbols) => Obj::Obarray(ObarrayData {
                    symbols: symbols.into_iter().collect(),
                    global: false,
                }),
                SerObj::Str(s) => Obj::Str(Arc::new(s)),
                SerObj::HashTable {
                    test,
                    slots,
                    free,
                    size,
                    weakness,
                    user_test,
                } => {
                    let mut t = ElHashTable::from_slots(test, slots, free, size, weakness);
                    t.user_test = user_test;
                    Obj::HashTable(t)
                }
                SerObj::CharTable {
                    subtype,
                    default,
                    parent,
                    extra,
                    contents,
                    ascii,
                } => Obj::CharTable(CharTable {
                    subtype,
                    default,
                    parent,
                    extra,
                    contents: CharTable::unflatten(&contents),
                    ascii: match ascii {
                        Some(v) => CtAscii::Val(v),
                        None => CtAscii::Tree,
                    },
                }),
                SerObj::Closure {
                    required,
                    optional,
                    rest,
                    body,
                    is_macro,
                    env,
                    dynamic,
                    arglist,
                    src_body,
                } => Obj::Closure {
                    params: Rc::new(Params {
                        required,
                        optional,
                        rest,
                    }),
                    src: Rc::new(ClosureSrc {
                        arglist,
                        body: src_body,
                        raw_body: None,
                    }),
                    body: Rc::new(body),
                    is_macro,
                    env: self.rebuild_lex(env),
                    dynamic,
                },
            };
            self.arena.push(obj);
        }
    }
    /// Bind a closure's params into the already-open current scope.
    pub fn bind_params_into_scope(
        &mut self,
        params: &Params,
        args: &[Value],
    ) -> Result<(), String> {
        if args.len() < params.required.len() {
            return Err("wrong-number-of-arguments".to_string());
        }
        let max = params.required.len() + params.optional.len();
        if params.rest.is_none() && args.len() > max {
            return Err("wrong-number-of-arguments".to_string());
        }
        let mut i = 0;
        for &id in &params.required {
            self.bind_here(id, args[i].clone());
            i += 1;
        }
        for &id in &params.optional {
            let v = args.get(i).cloned().unwrap_or(Value::Undef);
            self.bind_here(id, v);
            i += 1;
        }
        if let Some(id) = params.rest {
            let rest = args.get(i..).map(|s| s.to_vec()).unwrap_or_default();
            let lst = self.list_from(rest);
            self.bind_here(id, lst);
        }
        Ok(())
    }

    /// Parse a lambda list form into structured params (interning the symbols).
    pub fn parse_params(&mut self, arglist: &Value) -> Result<Params, String> {
        let items = self.list_vec(arglist).ok_or("malformed lambda list")?;
        let mut p = Params {
            required: vec![],
            optional: vec![],
            rest: None,
        };
        let mut mode = 0u8;
        for it in items {
            let id = self.sym_handle(&it).ok_or("lambda list: expected symbol")?;
            let name = self.sym_name(&it).unwrap_or_default();
            match name.as_str() {
                "&optional" => mode = 1,
                "&rest" => mode = 2,
                _ => match mode {
                    0 => p.required.push(id),
                    1 => p.optional.push(id),
                    _ => p.rest = Some(id),
                },
            }
        }
        Ok(p)
    }

    /// What `f` currently names, following the same alias chain as
    /// [`Self::resolve_function`] but building none of the callable — see
    /// [`FnKind`]. Used by the pre-argument arity guard at both compile and run
    /// time, so the two always agree on what counts as a subr.
    pub fn fn_kind(&self, f: &Value) -> FnKind {
        let mut cur = f.clone();
        for _ in 0..64 {
            let next = match self.obj(&cur) {
                Some(Obj::Subr { min, max, .. }) => return FnKind::Subr(*min, *max),
                Some(Obj::Symbol(s)) => s.function.clone(),
                Some(_) => return FnKind::Other,
                None => return FnKind::Vacant,
            };
            match next {
                Some(v) => cur = v,
                None => return FnKind::Vacant,
            }
        }
        FnKind::Other
    }

    /// Record that elisp-level `fset`/`defalias` pointed `sym` at a subr. See
    /// `Self::subr_aliased`.
    pub fn note_subr_alias(&mut self, sym: &Value, def: &Value) {
        if matches!(self.fn_kind(def), FnKind::Subr(..)) {
            if let Some(id) = self.sym_handle(sym) {
                self.subr_aliased.insert(id);
            }
        }
    }

    /// Whether `sym` has ever been `fset` to a subr. See `Self::subr_aliased`.
    pub fn is_subr_aliased(&self, sym: &Value) -> bool {
        self.sym_handle(sym)
            .is_some_and(|id| self.subr_aliased.contains(&id))
    }

    /// Resolve a function designator (symbol → function cell, following aliases;
    /// or a literal closure/subr object).
    /// Follow `f` through symbol function cells; `Some(list)` when it ends at a
    /// cons whose car is `lambda` (eval.c `funcall_general`'s `Qlambda` case).
    pub fn indirect_lambda_list(&self, f: &Value) -> Option<Value> {
        let mut cur = f.clone();
        for _ in 0..64 {
            match self.obj(&cur) {
                Some(Obj::Symbol(s)) => cur = s.function.clone()?,
                Some(Obj::Cons(car, _)) => {
                    return (self.sym_name(car).as_deref() == Some("lambda")).then_some(cur);
                }
                _ => return None,
            }
        }
        None
    }
    /// Follow `f` through symbol function cells; `Some(fundef)` when it ends at
    /// an `(autoload FILE ...)` object (eval.c `funcall_general`'s autoload
    /// case), which a call must load before it can run.
    pub fn indirect_autoload(&self, f: &Value) -> Option<Value> {
        let mut cur = f.clone();
        for _ in 0..64 {
            match self.obj(&cur) {
                Some(Obj::Symbol(s)) => cur = s.function.clone()?,
                Some(Obj::Cons(car, _)) => {
                    return (self.sym_name(car).as_deref() == Some("autoload")).then_some(cur);
                }
                _ => return None,
            }
        }
        None
    }
    pub fn resolve_function(&self, f: &Value) -> Result<Resolved, String> {
        let mut cur = f.clone();
        for _ in 0..64 {
            match self.obj(&cur) {
                Some(Obj::Subr { f, min, max, name }) => {
                    return Ok(Resolved::Subr {
                        f: *f,
                        min: *min,
                        max: *max,
                        name: name.clone(),
                    })
                }
                Some(Obj::Closure {
                    params,
                    body,
                    is_macro,
                    env,
                    dynamic,
                    ..
                }) => {
                    return Ok(Resolved::Closure {
                        params: params.clone(),
                        body: body.clone(),
                        is_macro: *is_macro,
                        env: env.clone(),
                        dynamic: *dynamic,
                        object: cur.clone(),
                    })
                }
                Some(Obj::Symbol(s)) => match &s.function {
                    Some(def) => cur = def.clone(),
                    None => return Err(format!("void-function: {}", s.name)),
                },
                // NOTE: no `pending_error` here. This function is also called
                // speculatively (`macroexpand_1` asks whether a head names a
                // macro), so a side effect would outlive the failed probe and be
                // mistaken for the next real error.
                //
                // `t` and `nil` ARE symbols in Emacs — they just have no function
                // cell — so calling one is `void-function`, not `invalid-function`.
                // elisprs represents them as `Value::Bool`/`Value::Undef` rather
                // than heap symbols, so they need naming here.
                None if matches!(cur, Value::Bool(true)) => {
                    return Err("void-function: t".to_string())
                }
                None if matches!(cur, Value::Undef | Value::Bool(false)) => {
                    return Err("void-function: nil".to_string())
                }
                _ => return Err(format!("invalid-function: {}", self.print(&cur, true))),
            }
        }
        Err("function indirection too deep".to_string())
    }

    // ── printing ──
    pub fn print(&self, v: &Value, readable: bool) -> String {
        self.print_overflow.set(false);
        self.print_backquote_depth.set(0);
        self.print_labels.borrow_mut().clear();
        self.print_being.borrow_mut().clear();
        self.print_next_label.set(1);
        // `print-circle` is opt-in: only then does the printer pay for the
        // reference-counting pre-pass that finds the objects needing `#N=` labels.
        self.print_circle_on.set(self.print_flag("print-circle"));
        self.print_gensym_on.set(self.print_flag("print-gensym"));
        if self.print_circle_on.get() {
            self.print_next_label.set(1);
            self.print_preprocess(v);
        }
        self.print_inner(v, readable, 0)
    }

    /// print.c `print_preprocess`: fill the label table from the structure of V.
    ///
    /// The label NUMBER is assigned here, at the moment an object is met for the
    /// SECOND time in this traversal — not when it is finally printed. The two
    /// orders differ, and the difference is observable: in
    /// `(let ((print-circle t)) (prin1-to-string ROOT))` over a graph where the
    /// vector element printed first is met-twice later than a cons printed after
    /// it, Emacs answers `([#2=#s(r …) [#1=(9 . 9) …]] #1# (#2# 3))` — `#2` before
    /// `#1` in the output. Numbering at print time gets the labels backwards.
    ///
    /// Traversal is print.c's explicit-stack DFS: for a cons, push the CDR (unless
    /// nil) and continue into the CAR; for a vector-like, push every element and
    /// take them left to right. An object met again is neither renumbered nor
    /// re-descended, so a cycle terminates.
    ///
    /// The table doubles as print.c's status field: `0` is `Qt` ("seen once, no
    /// label"), `-N` is "label N assigned, not yet printed", `N` is "already
    /// printed as `#N=`".
    ///
    /// Candidates are what `PRINT_CIRCLE_CANDIDATE_P` accepts: cons, vector,
    /// record, char-table, closure, hash-table — and STRING, which print.c lists
    /// first (`STRINGP (obj) || CONSP (obj) || ...`). The containers are also what
    /// makes a cycle safe under `print-circle` t: the depth ceiling does NOT run
    /// in that mode (Emacs prints a 250-deep nest fine), so termination rests on
    /// every container that can close a cycle being labellable. A string closes
    /// nothing, but it is shareable, and since shard format v10 made it an arena
    /// object (`Obj::Str`) it has the identity the label table needs:
    ///
    /// ```text
    ///   (let ((print-circle t) (s "ab")) (prin1-to-string (list s s)))
    ///   emacs => "(#1=\"ab\" #1#)"
    ///   elisp => "(\"ab\" \"ab\")"   [before]
    /// ```
    ///
    /// which the fuzzer reached through an error datum:
    /// `(rassoc "!" (append (make-list 3 "foo10") 2))` signals with a list whose
    /// three elements are one string object.
    fn print_preprocess(&self, v: &Value) {
        let mut stack: Vec<Value> = Vec::new();
        let mut obj = v.clone();
        loop {
            if let Value::Obj(id) = obj {
                // The marker a char-table pushes after the slots of the sub-table
                // its `ascii` slot shares with the tree: reaching it is the SECOND
                // encounter, which is when print.c numbers an object.
                if id & CT_ASCII_LABEL != 0 {
                    let mut labels = self.print_labels.borrow_mut();
                    if let std::collections::hash_map::Entry::Vacant(e) = labels.entry(id) {
                        let n = self.print_next_label.get();
                        self.print_next_label.set(n + 1);
                        e.insert(-(n as i64));
                    }
                    drop(labels);
                    match stack.pop() {
                        Some(next) => {
                            obj = next;
                            continue;
                        }
                        None => break,
                    }
                }
                // Children in print order; `None` for a non-candidate.
                let children: Option<Vec<Value>> = match self.arena.get(id as usize) {
                    Some(Obj::Cons(car, cdr)) => {
                        // print.c: `if (!NILP (XCDR (obj))) push (XCDR (obj));
                        //           obj = XCAR (obj); continue;`
                        let mut kids = vec![car.clone()];
                        if el_truthy(cdr) {
                            kids.push(cdr.clone());
                        }
                        Some(kids)
                    }
                    // A zero-length string or vector is never labelled: Emacs
                    // shares one `zero_vector` / empty string, and prints
                    // `(let ((v (vector))) (list v v))` as `([] [])`, not
                    // `(#1=[] #1#)` (measured, 31.1; same for `""`).
                    Some(Obj::Vector(items)) if items.is_empty() => None,
                    Some(Obj::Str(a)) if a.is_empty() => None,
                    Some(Obj::Vector(items)) | Some(Obj::Record(items)) => Some(items.clone()),
                    // print.c:1431-1436 — "A string may have text properties,
                    // which can be circular": the children are the plists of the
                    // string's text-property INTERVALS, reached through
                    // `traverse_intervals_noorder`.
                    //
                    // Emacs walks intervals; this heap stores one plist per
                    // CHARACTER, so the run grouping has to be reconstructed with
                    // exactly the test `string_prop_intervals` prints with, or the
                    // counts disagree with Emacs's. Visiting per character instead
                    // makes every value inside a multi-character run look shared and
                    // earns it a `#N=` label Emacs does not print:
                    // `(put-text-property 0 3 'p '(1) (copy-sequence "abc"))`
                    // printed `#("abc" 0 3 (p #1=(1)))` against Emacs's
                    // `#("abc" 0 3 (p (1)))`.
                    //
                    // Without this arm at all, a cycle THROUGH a text property —
                    // which `#1=#("x" 0 1 (p #1#))` reads and `put-text-property`
                    // builds — was never labelled and the printer recursed into it
                    // until the stack overflowed.
                    Some(Obj::Str(a)) => {
                        let kids: Vec<Value> = self
                            .string_intervals(a)
                            .into_iter()
                            .filter(|(_, _, p)| el_truthy(p))
                            .map(|(_, _, p)| p)
                            .collect();
                        Some(kids)
                    }
                    // print.c walks a char-table as a vector: defalt, parent,
                    // purpose, the cached ASCII slot, the 64 contents slots,
                    // then the extras. A sub-char-table is not a heap object,
                    // but the depth-3 table `ascii` caches is the SAME object
                    // as the tree's `[0][0][0]`, so it is met twice and gets a
                    // label under `print-circle`, keyed by a synthetic id.
                    Some(Obj::CharTable(t)) => {
                        let mut kids = vec![t.default.clone(), t.parent.clone(), t.subtype.clone()];
                        let shared = matches!(t.ascii, CtAscii::Tree);
                        match &t.ascii {
                            CtAscii::Val(v) => kids.push(v.clone()),
                            CtAscii::Tree => {
                                if let Some(sub) = t.ascii_table() {
                                    sub.leaf_values(&mut kids);
                                }
                                // The shared table is met a second time on the way
                                // down the tree, after its own slots: a marker object
                                // numbers it at that point in the walk.
                                kids.push(Value::Obj(id | CT_ASCII_LABEL));
                            }
                        }
                        for slot in &t.contents {
                            slot.leaf_values(&mut kids, shared);
                        }
                        kids.extend(t.extra.iter().cloned());
                        Some(kids)
                    }
                    Some(Obj::Closure { src, .. }) => {
                        let mut kids = vec![src.arglist.clone()];
                        kids.extend(src.body.iter().cloned());
                        Some(kids)
                    }
                    Some(Obj::HashTable(t)) => {
                        let mut kids = Vec::with_capacity(t.count() * 2);
                        for (k, val) in t.pairs() {
                            kids.push(k.clone());
                            kids.push(val.clone());
                        }
                        Some(kids)
                    }
                    // `(! NILP (Vprint_gensym) && SYMBOLP (obj) && !SYMBOL_INTERNED_P
                    // (obj))`: a shared gensym gets a label, so `(list s s)` prints
                    // `(#1=#:x #1#)`. A leaf — it has no children to descend into.
                    Some(Obj::Symbol(_))
                        if self.print_gensym_on.get() && !self.interned_in_standard_obarray(id) =>
                    {
                        Some(Vec::new())
                    }
                    _ => None,
                };
                if let Some(kids) = children {
                    let mut labels = self.print_labels.borrow_mut();
                    match labels.get(&id).copied() {
                        // `Qt`: OBJ appears more than once. Number it now.
                        Some(0) => {
                            let n = self.print_next_label.get();
                            self.print_next_label.set(n + 1);
                            labels.insert(id, -(n as i64));
                        }
                        // Already numbered — print.c's `if (SYMBOLP (num))` is false,
                        // so no new index and no descent.
                        Some(_) => {}
                        None => {
                            labels.insert(id, 0);
                            drop(labels);
                            // Pushed in reverse so `pop` yields them left to right,
                            // which is what print.c's array entry does; anything a
                            // child pushes lands above its siblings, so each subtree
                            // completes before the next sibling — a plain DFS.
                            stack.extend(kids.into_iter().rev());
                        }
                    }
                }
            }
            match stack.pop() {
                Some(next) => obj = next,
                None => break,
            }
        }
    }

    /// The `#N=` / `#N#` prefix for OBJ, or None when it needs no label — print.c
    /// `print_object`'s `PRINT_CIRCLE_CANDIDATE_P` arm.
    ///
    /// Returns `Some(Err(text))` when the object was already printed — the caller
    /// emits `text` (`#N#`) INSTEAD of the object — and `Some(Ok(text))` on the
    /// first visit, where `text` (`#N=`) is a prefix and the object still prints
    /// in full. A `0` slot is print.c's `Qt`: a candidate that turned out not to be
    /// shared, which prints with no label at all.
    #[allow(clippy::result_large_err)]
    fn circle_label(&self, v: &Value) -> Option<Result<String, String>> {
        let Value::Obj(id) = v else { return None };
        let mut labels = self.print_labels.borrow_mut();
        let slot = labels.get_mut(id)?;
        match (*slot).cmp(&0) {
            std::cmp::Ordering::Equal => None,
            // Negative: "hasn't been printed yet" — emit `#N=` and flip the sign.
            std::cmp::Ordering::Less => {
                let n = -*slot;
                *slot = n;
                Some(Ok(format!("#{n}=")))
            }
            std::cmp::Ordering::Greater => Some(Err(format!("#{slot}#"))),
        }
    }

    /// Like `print`, but returns Emacs's `error "Apparently circular structure
    /// being printed"` when the value nested `PRINT_CIRCLE` deep (matching
    /// print.c: with `print-circle` nil, that depth signals rather than prints).
    pub fn print_checked(&self, v: &Value, readable: bool) -> Result<String, String> {
        let s = self.print(v, readable);
        if self.print_overflow.get() {
            return Err("Apparently circular structure being printed".to_string());
        }
        Ok(s)
    }

    /// Read a non-negative integer dynamic var (`print-length`/`print-level`) for
    /// the printer; None when unset/nil/negative (i.e. no limit).
    fn print_limit(&self, name: &str) -> Option<usize> {
        let id = *self.obarray.get(name)?;
        match self.arena.get(id as usize)? {
            Obj::Symbol(s) => match s.value.as_ref()? {
                Value::Int(n) if *n >= 0 => Some(*n as usize),
                _ => None,
            },
            _ => None,
        }
    }

    /// print.c `float_to_string` for a finite F: `float-output-format`, when it
    /// is a string Emacs accepts (`%.` then at most `DBL_DIG` digits, zero only
    /// for `f`, then one of `e` `f` `g`), and the shortest round-trip form
    /// otherwise. A result that would not read back as a float gets `.0`, except
    /// under `%.0f`.
    fn float_to_string(&self, f: f64) -> String {
        let spec = self
            .obarray
            .get("float-output-format")
            .and_then(|id| match self.arena.get(*id as usize) {
                Some(Obj::Symbol(s)) => s.value.clone(),
                _ => None,
            })
            .and_then(|v| self.str_text(&v).map(str::to_string));
        let Some((prec, conv)) = spec.as_deref().and_then(parse_float_output_format) else {
            return format_float(f);
        };
        let s = match conv {
            'f' => format!("{f:.prec$}", prec = prec.unwrap_or(0)),
            'e' => {
                let e_form = format!("{:.*e}", prec.unwrap_or(0), f);
                let (mantissa, exp) = e_form.rsplit_once('e').unwrap_or((&e_form, "0"));
                let exp: i32 = exp.parse().unwrap_or(0);
                let sign = if exp < 0 { '-' } else { '+' };
                format!("{mantissa}e{sign}{:02}", exp.abs())
            }
            _ => format_g(f, prec.unwrap_or(0)),
        };
        if prec == Some(0) {
            return s;
        }
        // The first character that is not a digit or `-` must be a `.` with a
        // digit after it, or an exponent.
        match s.find(|c: char| !c.is_ascii_digit() && c != '-') {
            None => format!("{s}.0"),
            Some(i) if i + 1 == s.len() && s.ends_with('.') => format!("{s}0"),
            _ => s,
        }
    }

    /// The body of a string under `prin1`, a port of print.c's string loop.
    ///
    /// `"` and `\` are backslashed; `print-escape-newlines` writes newline and
    /// formfeed as `\n` / `\f`; `print-escape-control-characters` writes the
    /// other control characters through `octalout`; and
    /// `print-escape-multibyte` writes every non-ASCII character as `\xXXXX`
    /// (at least four hex digits), following it with `\ ` when the next
    /// character is a hex digit that would otherwise extend the escape.
    fn escape_string_body(&self, s: &str) -> String {
        let esc_newlines = self.print_flag("print-escape-newlines");
        let esc_control = self.print_flag("print-escape-control-characters");
        let esc_multibyte = self.print_flag("print-escape-multibyte");
        let chars: Vec<char> = s.chars().collect();
        let mut out = String::with_capacity(s.len() + 2);
        let mut need_nonhex = false;
        for (i, &c) in chars.iter().enumerate() {
            if let Some(b) = crate::chars::raw_byte(c) {
                out.push_str(&format!("\\{b:o}"));
                need_nonhex = false;
                continue;
            }
            if esc_multibyte && !c.is_ascii() {
                out.push_str(&format!("\\x{:04x}", c as u32));
                need_nonhex = true;
                continue;
            }
            if need_nonhex && c.is_ascii_hexdigit() {
                out.push_str("\\ ");
            }
            need_nonhex = false;
            match c {
                '\n' if esc_newlines => out.push_str("\\n"),
                '\u{c}' if esc_newlines => out.push_str("\\f"),
                '"' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                c if esc_control && c.is_ascii_control() => {
                    // `octalout`: three digits when C needs them or when the
                    // next character is an octal digit, else as few as fit.
                    let next_octal = chars.get(i + 1).is_some_and(|n| ('0'..='7').contains(n));
                    let c = c as u32;
                    let digits = if c > 0o77 || next_octal {
                        3
                    } else if c > 0o7 {
                        2
                    } else {
                        1
                    };
                    out.push_str(&format!("\\{c:0digits$o}"));
                }
                _ => out.push(c),
            }
        }
        out
    }

    /// `print-integers-as-characters`: print.c writes a fixnum as `?C` when it is
    /// a character that reads back as itself -- a printable ASCII character, one
    /// of `\b \t \n \f \r`, or a non-ASCII letter, number, punctuation, symbol
    /// or private-use character.  Marks, separators, format and control
    /// characters stay numbers.  `"'();[]{}` and the backslash are backslashed.
    fn int_as_character(&self, n: i64) -> Option<String> {
        use std::sync::OnceLock;
        static GRAPHIC: OnceLock<fancy_regex::Regex> = OnceLock::new();
        if !self.print_flag("print-integers-as-characters") {
            return None;
        }
        let c = char::from_u32(u32::try_from(n).ok()?)?;
        let body = match c {
            '\u{8}' => "\\b".to_string(),
            '\t' => "\\t".to_string(),
            '\n' => "\\n".to_string(),
            '\u{c}' => "\\f".to_string(),
            '\r' => "\\r".to_string(),
            ' ' => "\\s".to_string(),
            '"' | '\'' | '(' | ')' | ';' | '[' | '\\' | ']' | '{' | '}' => format!("\\{c}"),
            ' '..='~' => c.to_string(),
            c if c.is_ascii() => return None,
            c => {
                let graphic = GRAPHIC.get_or_init(|| {
                    fancy_regex::Regex::new(r"^[\p{L}\p{N}\p{P}\p{S}\p{Co}]$")
                        .expect("static regex")
                });
                if !graphic.is_match(&c.to_string()).unwrap_or(false) {
                    return None;
                }
                c.to_string()
            }
        };
        Some(format!("?{body}"))
    }

    /// True if a printer flag dynamic var (e.g. `print-escape-newlines`) is non-nil.
    fn print_flag(&self, name: &str) -> bool {
        self.print_flag_or(name, false)
    }

    /// Like `print_flag` but uses DEFAULT when the variable is unbound (e.g.
    /// `print-quoted` defaults to t).
    fn print_flag_or(&self, name: &str, default: bool) -> bool {
        match self
            .obarray
            .get(name)
            .and_then(|id| self.arena.get(*id as usize))
        {
            Some(Obj::Symbol(s)) => s.value.as_ref().map(el_truthy).unwrap_or(default),
            _ => default,
        }
    }

    /// Print a sequence's elements honoring `print-length` (truncate with `...`).
    fn print_seq(&self, items: &[Value], readable: bool, depth: usize) -> Vec<String> {
        let limit = self.print_limit("print-length");
        let mut parts = Vec::new();
        for (i, e) in items.iter().enumerate() {
            if limit.is_some_and(|lim| i >= lim) {
                parts.push("...".to_string());
                break;
            }
            parts.push(self.print_inner(e, readable, depth));
        }
        parts
    }

    /// One nesting level of the printer is a few Rust frames, and with
    /// `print-circle` non-nil there is no `PRINT_CIRCLE` ceiling at all, so a
    /// deep-but-finite nest recurses as deep as the data. Grow the stack on
    /// demand on the same thread, as `reader.rs`'s `read_form` and
    /// `run_closure` do, so a caller on a default-sized thread (an embedder, a
    /// libtest worker) prints what the `elisp` binary's interpreter thread prints.
    fn print_inner(&self, v: &Value, readable: bool, depth: usize) -> String {
        stacker::maybe_grow(128 * 1024, 8 * 1024 * 1024, || {
            self.print_inner_frame(v, readable, depth)
        })
    }

    fn print_ct_slot(&self, slot: &CtSlot, key: u32, readable: bool, depth: usize) -> String {
        match slot {
            CtSlot::Val(v) => self.print_inner(v, readable, depth),
            CtSlot::Sub(s) => self.print_sub_char_table(s, key, readable, depth),
        }
    }

    /// A sub-char-table. The one at `[0][0][0]` is the object `ascii` caches, so
    /// under `print-circle` it prints as `#N=` the first time and `#N#` after.
    fn print_sub_char_table(
        &self,
        sub: &SubCharTable,
        key: u32,
        readable: bool,
        depth: usize,
    ) -> String {
        if sub.depth == 3 && sub.min_char == 0 && self.print_circle_on.get() {
            let mut labels = self.print_labels.borrow_mut();
            if let Some(slot) = labels.get_mut(&key) {
                if *slot > 0 {
                    return format!("#{slot}#");
                }
                let n = -*slot;
                *slot = n;
                drop(labels);
                return format!("#{n}={}", self.print_sub_body(sub, key, readable, depth));
            }
        }
        self.print_sub_body(sub, key, readable, depth)
    }

    fn print_sub_body(&self, sub: &SubCharTable, key: u32, readable: bool, depth: usize) -> String {
        let mut parts = vec![sub.depth.to_string(), sub.min_char.to_string()];
        for slot in &sub.contents {
            parts.push(self.print_ct_slot(slot, key, readable, depth));
        }
        format!("#^^[{}]", parts.join(" "))
    }

    fn print_inner_frame(&self, v: &Value, readable: bool, depth: usize) -> String {
        // print.c `print_object`'s prologue, in its own order: the whole
        // `being_printed` mechanism (and the `PRINT_CIRCLE` ceiling that guards it)
        // is the `NILP (Vprint_circle)` arm, and the `#N=`/`#N#` label table is the
        // other. They are alternatives, never both.
        if self.print_circle_on.get() {
            match self.circle_label(v) {
                // Already printed once: emit the back-reference INSTEAD of
                // re-printing (this is what terminates a circular structure).
                Some(Err(backref)) => return backref,
                Some(Ok(prefix)) => {
                    return format!("{prefix}{}", self.print_body(v, readable, depth))
                }
                None => {}
            }
        } else {
            // `if (print_depth >= PRINT_CIRCLE) error ("Apparently circular
            // structure being printed");` — stop recursing (both to match Emacs and
            // to keep the Rust call stack bounded) and flag it for `print_checked`.
            if depth >= PRINT_CIRCLE {
                self.print_overflow.set(true);
                return String::new();
            }
            // `for (int i = 0; i < print_depth; i++) if (BASE_EQ (obj,
            // being_printed[i])) → "#i"`. An object that is its own ancestor prints
            // as the index of the enclosing copy rather than recursing forever.
            let id = match v {
                Value::Obj(id) => Some(*id),
                _ => None,
            };
            if id.is_some() {
                let being = self.print_being.borrow();
                for (i, slot) in being.iter().take(depth).enumerate() {
                    if *slot == id {
                        return format!("#{i}");
                    }
                }
            }
            // `being_printed[print_depth] = obj;`
            let mut being = self.print_being.borrow_mut();
            if being.len() <= depth {
                being.resize(depth + 1, None);
            }
            being[depth] = id;
        }
        self.print_body(v, readable, depth)
    }

    /// `print_inner` minus the depth guard and the `print-circle` labelling — the
    /// actual per-type rendering. Split out so a labelled object can emit its
    /// `#N=` prefix and then print its body without re-entering the label check
    /// (which would see the label already assigned and emit `#N#` forever).
    fn print_body(&self, v: &Value, readable: bool, depth: usize) -> String {
        // A string OBJECT renders through the `Value::Str` arm below on a view of
        // its current text. The view shares the cell's `Arc`, which is what the
        // `#("abc" 0 3 (p 1))` propertized form looks its intervals up under.
        let view;
        let v = match self.obj(v) {
            Some(Obj::Str(s)) => {
                view = Value::Str(Arc::clone(s));
                &view
            }
            _ => v,
        };
        match v {
            Value::Undef => "nil".to_string(),
            Value::Bool(true) => "t".to_string(),
            Value::Bool(false) => "nil".to_string(),
            Value::Int(n) => self.int_as_character(*n).unwrap_or_else(|| n.to_string()),
            Value::Float(f) => {
                // Emacs's read syntax for the non-finite floats.
                if f.is_nan() {
                    // print.c prints the NaN's significand, not a fixed 0:
                    // `(read "3.7e+NaN")' prints back as `3.0e+NaN'. See
                    // `reader::NAN_PAYLOAD_MASK'.
                    let payload = f.to_bits() & crate::reader::NAN_PAYLOAD_MASK;
                    let sign = if f.is_sign_negative() { "-" } else { "" };
                    format!("{sign}{payload}.0e+NaN")
                } else if f.is_infinite() {
                    if *f < 0.0 { "-1.0e+INF" } else { "1.0e+INF" }.to_string()
                } else {
                    self.float_to_string(*f)
                }
            }
            Value::Str(s) => {
                if readable {
                    let t = self.escape_string_body(s);
                    // A propertized string prints as `#("text" START END (plist) …)`.
                    let intervals = self.string_prop_intervals(s, depth);
                    if intervals.is_empty() {
                        format!("\"{t}\"")
                    } else {
                        format!("#(\"{t}\"{intervals})")
                    }
                } else {
                    s.to_string()
                }
            }
            Value::Obj(id) => match self.arena.get(*id as usize) {
                // Unreachable: `print_body` replaced a string object with a view
                // of its text before this match. Here for exhaustiveness.
                Some(Obj::Str(s)) => self.print_body(&Value::Str(Arc::clone(s)), readable, depth),
                Some(Obj::Symbol(s)) => {
                    if readable {
                        // print.c: `if (escapeflag && print_gensym &&
                        // !SYMBOL_INTERNED_IN_INITIAL_OBARRAY_P (obj))` prints `#:`
                        // and then the name — with no `##` for an empty one.
                        if self.print_gensym_on.get() && !self.interned_in_standard_obarray(*id) {
                            let name = if s.name.is_empty() {
                                String::new()
                            } else {
                                print_symbol_readable(&s.name)
                            };
                            return format!("#:{name}");
                        }
                        print_symbol_readable(&s.name)
                    } else {
                        s.name.clone()
                    }
                }
                Some(Obj::Cons(..)) => self.print_list(v, readable, depth),
                Some(Obj::Vector(items)) => {
                    // NO `print-level` check: print.c tests `Vprint_level` in exactly
                    // one place — `case Lisp_Cons` — so only a LIST is ever replaced
                    // by `...`. A vector still costs a level (`print_depth++` runs
                    // for every object), it just cannot be truncated itself:
                    // `(let ((print-level 2)) [[[[1]]]])` prints in full, while the
                    // list one level down in `(([[(1)]]))` becomes `...`.
                    let parts = self.print_seq(items, readable, depth + 1);
                    format!("[{}]", parts.join(" "))
                }
                Some(Obj::Record(items)) => {
                    // No `print-level` check, for the same reason as `Obj::Vector`
                    // above: print.c truncates only conses.
                    // Emacs record syntax `#s(SLOT0 SLOT1 …)` — slot 0 is the type
                    // symbol, printed like any other slot (so a cl-defstruct
                    // instance reads back as `#s(NAME …)`).
                    let parts = self.print_seq(items, readable, depth + 1);
                    format!("#s({})", parts.join(" "))
                }
                Some(Obj::BoolVector(bits)) => {
                    // Emacs prints a bool-vector as `#&LEN"PACKED"`, where PACKED is
                    // the bits LSB-first in `ceil(LEN/8)` bytes. The byte string
                    // uses print.c's rules: `"`/`\` are backslash-escaped, bytes
                    // >= 128 are `\OOO` octal, all others (incl. controls) are raw.
                    let nbytes = bits.len().div_ceil(8);
                    let mut packed = vec![0u8; nbytes];
                    for (i, &b) in bits.iter().enumerate() {
                        if b {
                            packed[i / 8] |= 1 << (i % 8);
                        }
                    }
                    // The packed bytes go through print.c's string rules, which
                    // include `print-escape-control-characters`: with it set a
                    // zero byte prints as `\0` rather than as a raw NUL, so
                    // `(prin1-to-string (make-bool-vector 4 nil))` is
                    // `"#&4\"\\0\""` under the flag and `"#&4\"^@\""` without it.
                    let esc_ctl = self.print_flag("print-escape-control-characters");
                    let mut inner = String::new();
                    for &byte in &packed {
                        match byte {
                            b'"' => inner.push_str("\\\""),
                            b'\\' => inner.push_str("\\\\"),
                            0..=0x1f | 0x7f if esc_ctl => inner.push_str(&format!("\\{byte:o}")),
                            0..=127 => inner.push(byte as char),
                            _ => inner.push_str(&format!("\\{byte:o}")),
                        }
                    }
                    format!("#&{}\"{}\"", bits.len(), inner)
                }
                // `#^[DEFALT PARENT PURPOSE ASCII CONTENTS×64 EXTRAS…]`, a
                // sub-char-table as `#^^[DEPTH MIN-CHAR SLOTS…]`: print.c prints
                // both as vectors of their raw slots.
                Some(Obj::CharTable(t)) => {
                    let key = match v {
                        Value::Obj(id) => *id | CT_ASCII_LABEL,
                        _ => 0,
                    };
                    let mut parts = vec![
                        self.print_inner(&t.default, readable, depth + 1),
                        self.print_inner(&t.parent, readable, depth + 1),
                        self.print_inner(&t.subtype, readable, depth + 1),
                    ];
                    parts.push(match &t.ascii {
                        CtAscii::Val(a) => self.print_inner(a, readable, depth + 1),
                        CtAscii::Tree => match t.ascii_table() {
                            Some(sub) => self.print_sub_char_table(sub, key, readable, depth + 1),
                            None => "nil".to_string(),
                        },
                    });
                    for slot in &t.contents {
                        parts.push(self.print_ct_slot(slot, key, readable, depth + 1));
                    }
                    for e in &t.extra {
                        parts.push(self.print_inner(e, readable, depth + 1));
                    }
                    format!("#^[{}]", parts.join(" "))
                }
                // A bignum prints exactly like a fixnum — same type in elisp.
                Some(Obj::Bignum(b)) => b.to_string(),
                Some(Obj::Buffer(idx)) => {
                    match self.buffers.get(*idx).and_then(|b| b.name.as_ref()) {
                        // print.c `print_vectorlike`: `princ` and `%s` give a
                        // live buffer as its name alone.
                        Some(name) if !readable => name.clone(),
                        Some(name) => format!("#<buffer {name}>"),
                        None => "#<killed buffer>".to_string(),
                    }
                }
                Some(Obj::Marker(m)) => {
                    let md = m.borrow();
                    let moves = if md.insertion_type {
                        "(moves after insertion) "
                    } else {
                        ""
                    };
                    match md
                        .buffer
                        .and_then(|bi| self.buffers.get(bi).and_then(|b| b.name.as_ref()))
                    {
                        Some(name) => format!("#<marker {moves}at {} in {}>", md.pos, name),
                        None => format!("#<marker {moves}in no buffer>"),
                    }
                }
                Some(Obj::Window(w)) => crate::window::print_window(self, *w),
                Some(Obj::Frame(f)) => crate::window::print_frame(self, *f),
                Some(Obj::WindowConfig(_)) => "#<window-configuration>".to_string(),
                Some(Obj::Finalizer(_)) => "#<finalizer>".to_string(),
                Some(Obj::Overlay(o)) => {
                    let od = o.borrow();
                    match od
                        .buffer
                        .and_then(|bi| self.buffers.get(bi).and_then(|b| b.name.as_ref()))
                    {
                        Some(name) => {
                            format!("#<overlay from {} to {} in {}>", od.start, od.end, name)
                        }
                        None => "#<overlay in no buffer>".to_string(),
                    }
                }
                Some(Obj::Obarray(d)) => {
                    let n = if d.global {
                        self.obarray.len()
                    } else {
                        d.symbols.len()
                    };
                    format!("#<obarray n={n}>")
                }
                Some(Obj::Subr { name, .. }) => format!("#<subr {name}>"),
                Some(Obj::Closure {
                    is_macro,
                    env,
                    src,
                    dynamic,
                    ..
                }) => {
                    // Emacs: `#[ARGLIST BODY ENV]` for an interpreted closure, where
                    // ENV is the captured lexical alist — newest binding first — or
                    // `(t)` when nothing is captured. A macro is that, consed onto
                    // `macro`. A dynamically-bound function captures nothing at all
                    // and prints `nil` there — `(eval '(let ((x 1)) (lambda (y) x))
                    // nil)` is `#[(y) (x) nil]`, never `#[(y) (x) (t)]`.
                    let arglist = self.print_inner(&src.arglist, readable, depth + 1);
                    // eval.c `make-interpreted-closure`: the docstring and the
                    // interactive spec are slots 4 and 5, not body forms, and
                    // the vector is only as long as the last one present.
                    let slots = src.slots(self);
                    let body: Vec<String> = slots
                        .body
                        .iter()
                        .map(|f| self.print_inner(f, readable, depth + 1))
                        .collect();
                    let captures = if *dynamic {
                        "nil".to_string()
                    } else {
                        self.captured_alist(env, readable, depth + 1)
                    };
                    let mut extra = String::new();
                    if slots.doc.is_some() || slots.iform.is_some() {
                        let doc = slots.doc.clone().unwrap_or(Value::Undef);
                        extra = format!(" nil {}", self.print_inner(&doc, readable, depth + 1));
                    }
                    if let Some(iform) = &slots.iform {
                        // `ifcdr = CDR (iform)`: one element is the spec itself,
                        // more become the vector [SPEC MODES].
                        let spec = self.list_vec(iform).unwrap_or_default();
                        let shown = match spec.len() {
                            0..=2 => {
                                let v = spec.get(1).cloned().unwrap_or(Value::Undef);
                                self.print_inner(&v, readable, depth + 1)
                            }
                            _ => {
                                let modes: Vec<String> = spec[2..]
                                    .iter()
                                    .map(|m| self.print_inner(m, readable, depth + 1))
                                    .collect();
                                format!(
                                    "[{} ({})]",
                                    self.print_inner(&spec[1], readable, depth + 1),
                                    modes.join(" ")
                                )
                            }
                        };
                        extra.push(' ');
                        extra.push_str(&shown);
                    }
                    let closure = format!("#[{arglist} ({}) {captures}{extra}]", body.join(" "));
                    if *is_macro {
                        format!("(macro . {closure})")
                    } else {
                        closure
                    }
                }
                Some(Obj::HashTable(tbl)) => {
                    let (test, entries) = (&tbl.test, tbl.pairs().collect::<Vec<_>>());
                    // Emacs-30 syntax: omit `test` when eql (the default), and
                    // `data` when empty — `#s(hash-table test equal data (k v …))`.
                    let mut s = String::from("#s(hash-table");
                    // print.c: `test` unless eql (a `define-hash-table-test`
                    // table prints its NAME), then `weakness` unless nil.
                    match (&tbl.user_test, test) {
                        (Some((name, _, _)), _) => {
                            s.push_str(" test ");
                            s.push_str(&self.print_inner(name, readable, depth + 1));
                        }
                        (None, 0) => s.push_str(" test eq"),
                        (None, 2) => s.push_str(" test equal"),
                        _ => {}
                    }
                    if !el_nil(&tbl.weakness) {
                        s.push_str(" weakness ");
                        s.push_str(&self.print_inner(&tbl.weakness, readable, depth + 1));
                    }
                    if !entries.is_empty() {
                        s.push_str(" data (");
                        for (i, (k, v)) in entries.iter().enumerate() {
                            if i > 0 {
                                s.push(' ');
                            }
                            s.push_str(&self.print_inner(k, readable, depth + 1));
                            s.push(' ');
                            s.push_str(&self.print_inner(v, readable, depth + 1));
                        }
                        s.push(')');
                    }
                    s.push(')');
                    s
                }
                None => "#<dangling>".to_string(),
            },
            other => other.as_str_cow().into_owned(),
        }
    }
    fn print_list(&self, v: &Value, readable: bool, depth: usize) -> String {
        // print-level: a list one level too deep prints as `...`.
        if self
            .print_limit("print-level")
            .is_some_and(|lvl| depth + 1 > lvl)
        {
            return "...".to_string();
        }
        let nd = depth + 1;
        // Emacs abbreviates the two-element forms `(quote X)`/`(function X)`/`` (` X) ``
        // as `'X`/`#'X`/`` `X ``; longer lists with those heads print in full.
        // `(\, X)` / `(\,@ X)` abbreviate to `,X` / `,@X` only inside a
        // backquote, and each one uses up a level of it (print.c
        // `new_backquote_output`). Honored only when `print-quoted` is non-nil
        // (its default).
        if let Some(Obj::Cons(head, tail)) = self.obj(v) {
            let depth_now = self.print_backquote_depth.get();
            let prefix = if self.print_flag_or("print-quoted", true) {
                match self.obj(head) {
                    Some(Obj::Symbol(s)) => match s.name.as_str() {
                        "quote" => Some(("'", depth_now)),
                        "function" => Some(("#'", depth_now)),
                        "`" => Some(("`", depth_now + 1)),
                        "," if depth_now > 0 => Some((",", depth_now - 1)),
                        ",@" if depth_now > 0 => Some((",@", depth_now - 1)),
                        _ => None,
                    },
                    _ => None,
                }
            } else {
                None
            };
            if let Some((prefix, inner_depth)) = prefix {
                if let Some(Obj::Cons(arg, rest)) = self.obj(tail) {
                    if !el_truthy(rest) {
                        self.print_backquote_depth.set(inner_depth);
                        let body = self.print_inner(arg, readable, nd);
                        self.print_backquote_depth.set(depth_now);
                        return format!("{prefix}{body}");
                    }
                }
            }
        }
        // print.c pushes a `PE_list` continuation carrying `last`, `maxlen` and a
        // BRENT cycle detector (`tortoise`, step countdown `n`, step period `m`,
        // `tortoise_idx`), then prints the head's car and re-enters the loop. The
        // state is per-list, so a nested list gets its own detector, exactly as a
        // separate stack entry does in C.
        let print_length = self.print_limit("print-length");
        // `if (print_length == 0) print_c_string ("...)")` — before the car.
        if print_length == Some(0) {
            return "(...)".to_string();
        }
        let mut maxlen: i64 = print_length.map_or(i64::MAX, |n| n as i64);
        let mut out = String::from("(");
        let Some(Obj::Cons(car0, _)) = self.obj(v) else {
            return "()".to_string();
        };
        out.push_str(&self.print_inner(car0, readable, nd));
        let mut last = v.clone();
        let mut tortoise = match v {
            Value::Obj(id) => *id,
            _ => return "()".to_string(),
        };
        let (mut n, mut m, mut tortoise_idx): (i64, i64, i64) = (2, 2, 0);
        // `Lisp_Object next = XCDR (e->u.list.last);` — `last` always holds the
        // cons whose cdr the continuation is about to inspect.
        while let Some(Obj::Cons(_, cdr)) = self.obj(&last) {
            let next = cdr.clone();
            match &next {
                // Both nil representations end the list (a `(1 . nil)` cdr is the
                // one-element list `(1)`, never a dotted pair).
                Value::Undef | Value::Bool(false) => break,
                Value::Obj(id) if matches!(self.arena.get(*id as usize), Some(Obj::Cons(..))) => {
                    // A shared/circular tail prints as a dotted `#N#` back-reference
                    // (`#1=(1 2 . #1#)`) — the tail is a labelled object, so it must
                    // go through `print_inner` rather than continuing this loop.
                    // print.c checks this BEFORE the space, and before the tortoise.
                    // print.c: `if (!(NILP (num) || EQ (num, Qt)))` — only a
                    // NUMBERED tail takes the dotted branch. A `0` slot is `Qt`, a
                    // candidate that turned out unshared, and continues the list.
                    if self.print_circle_on.get()
                        && self
                            .print_labels
                            .borrow()
                            .get(id)
                            .is_some_and(|slot| *slot != 0)
                    {
                        out.push_str(" . ");
                        out.push_str(&self.print_inner(&next, readable, nd));
                        break;
                    }
                    out.push(' ');
                    maxlen -= 1;
                    if maxlen <= 0 {
                        out.push_str("...");
                        break;
                    }
                    last = next.clone();
                    n -= 1;
                    if n == 0 {
                        // "Double tortoise update period and teleport it." The
                        // teleport TAKES PRECEDENCE over the equality test, which is
                        // why the reported index only ever takes the values
                        // 0, 2, 6, 14, 30, … (2^k - 2) — it is the tortoise's
                        // position at the last teleport, not the cycle's period.
                        tortoise_idx += m;
                        m <<= 1;
                        n = m;
                        tortoise = *id;
                    } else if tortoise == *id {
                        // print.c's own comment: "This #N tail index is somewhat
                        // ambiguous; see bug#55395." The `)` is part of C's format
                        // string; here the shared `out.push(')')` below supplies it.
                        out.push_str(". #");
                        out.push_str(&tortoise_idx.to_string());
                        break;
                    }
                    let Some(Obj::Cons(a, _)) = self.obj(&last) else {
                        break;
                    };
                    out.push_str(&self.print_inner(a, readable, nd));
                }
                _ => {
                    out.push_str(" . ");
                    out.push_str(&self.print_inner(&next, readable, nd));
                    break;
                }
            }
        }
        out.push(')');
        out
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// Write `s` to stdout, or to the capture buffer when one is on.
    pub fn write_stdout(&mut self, s: &str) {
        self.arena.note_effect();
        use std::io::Write;
        match &mut self.capture {
            Some(buf) => buf.push_str(s),
            None => {
                let mut out = std::io::stdout();
                let _ = out.write_all(&chars::to_internal(s));
                let _ = out.flush();
            }
        }
    }

    /// Write program output to stdout (a PRINTCHARFUN of t in batch).
    pub fn emit(&mut self, s: &str) {
        self.write_stdout(s);
        if let Some(c) = s.chars().last() {
            self.stdout_last = c;
        }
        // print.c `printchar` / `strout`: every batch write to stdout sets
        // `noninteractive_need_newline = 1`, and the next `message` flushes
        // it as a newline on *stderr* so the two streams do not collide on
        // one line.
        self.need_newline = true;
    }

    /// Give the current buffer's own binding of an always-local variable a new
    /// value, as C sets a buffer slot: also when Lisp may not set it.
    pub fn set_slot(&mut self, var: &Value, val: Value) {
        if let Some(id) = self.sym_handle(var) {
            let bi = self.current;
            self.buffers[bi].locals.insert(id, Some(val));
        }
    }

    /// The current editing buffer.
    pub fn cur_buf(&mut self) -> &mut EditBuffer {
        &mut self.buffers[self.current]
    }
    /// The current editing buffer (shared).
    pub fn cur_buf_ref(&self) -> &EditBuffer {
        &self.buffers[self.current]
    }

    // ── buffer registry ──────────────────────────────────────────────────────
    /// The current buffer's object handle (`current-buffer`).
    pub fn current_buffer(&self) -> Value {
        self.buffers[self.current].self_obj.clone()
    }
    /// Resolve a buffer-or-name to a live buffer index. A buffer object resolves
    /// to its slot (even if killed → `None`); a string is looked up by name.
    pub fn resolve_buffer(&self, v: &Value) -> Option<usize> {
        match self.obj(v) {
            Some(Obj::Buffer(idx)) => {
                let idx = *idx;
                self.buffers.get(idx).filter(|b| b.name.is_some())?;
                Some(idx)
            }
            _ => self
                .str_text(v)
                .and_then(|name| self.find_buffer_by_name(name)),
        }
    }
    /// The slot a buffer *object* names, live or killed. `resolve_buffer` filters
    /// killed slots out; the three callers that follow Emacs's `Fget_buffer`
    /// (`get-buffer`, `set-buffer`, `buffer-name`) must be able to see them,
    /// because a killed buffer object stays a buffer object in Emacs and only
    /// `BUFFER_LIVE_P` distinguishes it.
    pub(crate) fn buffer_slot(&self, v: &Value) -> Option<usize> {
        match self.obj(v) {
            Some(Obj::Buffer(idx)) if *idx < self.buffers.len() => Some(*idx),
            _ => None,
        }
    }
    /// Port of `Fget_buffer` (`src/buffer.c`):
    ///
    /// ```c
    ///   if (BUFFERP (buffer_or_name)) return buffer_or_name;
    ///   CHECK_STRING (buffer_or_name);
    ///   return Fcdr (Fassoc (buffer_or_name, Vbuffer_alist, Qnil));
    /// ```
    ///
    /// A buffer object is returned unchanged whether or not it is live — only
    /// the name lookup can answer nil — and anything that is neither a buffer
    /// nor a string signals `(wrong-type-argument stringp X)` before any lookup
    /// happens. `Ok(None)` is Emacs's nil.
    pub fn get_buffer(&self, v: &Value) -> Result<Option<usize>, String> {
        if let Some(idx) = self.buffer_slot(v) {
            return Ok(Some(idx));
        }
        match self.str_text(v) {
            Some(name) => Ok(self.find_buffer_by_name(name)),
            None => Err(format!(
                "wrong-type-argument: stringp {}",
                self.print(v, true)
            )),
        }
    }
    /// Port of `nsberror` (`src/buffer.c`) — the "no such buffer" signal shared
    /// by every buffer-taking subr:
    ///
    /// ```c
    ///   if (STRINGP (spec)) error ("No buffer named %s", SDATA (spec));
    ///   error ("Invalid buffer argument");
    /// ```
    ///
    /// The name goes in unquoted (`SDATA`, not `prin1`).
    pub fn nsberror(&self, v: &Value) -> String {
        match self.str_text(v) {
            Some(name) => format!("error: No buffer named {name}"),
            None => "error: Invalid buffer argument".to_string(),
        }
    }
    /// Index of the live buffer named `name`, if any.
    pub fn find_buffer_by_name(&self, name: &str) -> Option<usize> {
        self.buffers
            .iter()
            .position(|b| b.name.as_deref() == Some(name))
    }
    /// Allocate a fresh buffer slot named `name` and return its `Obj::Buffer`
    /// handle. The caller guarantees `name` is not already taken.
    fn new_buffer(&mut self, name: String) -> Value {
        let idx = self.buffers.len();
        let locals = self.initial_slots(&name);
        self.buffers.push(EditBuffer {
            overlays: Vec::new(),
            name: Some(name),
            self_obj: Value::Undef,
            multibyte: true,
            text: Vec::new(),
            props: Vec::new(),
            prop_bounds: Vec::new(),
            markers: Vec::new(),
            point: 1,
            begv: 1,
            zv: 1,
            mark: Value::Undef,
            se_markers: Vec::new(),
            restrict_stack: Vec::new(),
            locals,
            local_map: Value::Undef,
            mods: ModCounts::default(),
            has_intervals: false,
            list_order: 0,
            inhibit_hooks: false,
        });
        self.buffer_order_seq += 1;
        self.buffers[idx].list_order = self.buffer_order_seq;
        let handle = self.alloc(Obj::Buffer(idx));
        self.buffers[idx].self_obj = handle.clone();
        handle
    }
    /// `(get-buffer-create NAME)` — the live buffer named NAME, creating it if
    /// absent. Returns its buffer object.
    pub fn get_buffer_create(&mut self, name: &str) -> Value {
        match self.find_buffer_by_name(name) {
            Some(idx) => self.buffers[idx].self_obj.clone(),
            None => self.new_buffer(name.to_string()),
        }
    }
    /// `(generate-new-buffer-name NAME &optional IGNORE)`. Port of
    /// `Fgenerate_new_buffer_name` (`src/buffer.c`):
    ///
    /// ```c
    ///   if ((!NILP (ignore) && !NILP (Fstring_equal (name, ignore)))
    ///       || NILP (Fget_buffer (name)))
    ///     return name;
    ///
    ///   if (SREF (name, 0) != ' ') /* See bug#1229.  */
    ///     genbase = name;
    ///   else
    ///     {
    ///       int i = get_random () % 1000000;
    ///       sprintf (number, "-%d", i);
    ///       genbase = concat2 (name, lnumber);
    ///       if (NILP (Fget_buffer (genbase)))
    ///         return genbase;
    ///     }
    ///
    ///   for (ptrdiff_t count = 2; ; count++)
    ///     {
    ///       sprintf (number, "<%"pD"d>", count);
    ///       Lisp_Object gentemp = concat2 (genbase, lnumber);
    ///       if (!NILP (Fstring_equal (gentemp, ignore))
    ///           || NILP (Fget_buffer (gentemp)))
    ///         return gentemp;
    ///     }
    /// ```
    ///
    /// Two behaviors that a plain `NAME<N>` counter gets wrong:
    ///
    /// - a **hidden** name (leading space, e.g. ` *load*` / ` *temp*`) that is
    ///   taken gets a random `-NNNNNN` suffix *first*, so nested `with-temp-buffer`
    ///   / `load` do not walk a `<2>`, `<3>`, … chain. This is observable:
    ///   `(buffer-name (generate-new-buffer " *load*"))` under a load is
    ///   ` *load*-711551` in Emacs 30.2, not ` *load*<2>`.
    /// - IGNORE names a buffer that may be reused even though it exists — the
    ///   check applies both to NAME itself and to every `<N>` candidate, which is
    ///   what lets `rename-buffer` accept the current buffer's own name.
    pub fn generate_new_buffer_name(&self, name: &str, ignore: Option<&str>) -> String {
        if ignore == Some(name) || self.find_buffer_by_name(name).is_none() {
            return name.to_string();
        }
        let genbase = if !name.starts_with(' ') {
            name.to_string()
        } else {
            let cand = format!("{name}-{}", crate::builtins::rng_next() % 1_000_000);
            if self.find_buffer_by_name(&cand).is_none() {
                return cand;
            }
            cand
        };
        let mut count = 2;
        loop {
            let cand = format!("{genbase}<{count}>");
            if ignore == Some(cand.as_str()) || self.find_buffer_by_name(&cand).is_none() {
                return cand;
            }
            count += 1;
        }
    }
    /// `(set-buffer BUFFER-OR-NAME)` — make it current, returning its object.
    /// Port of `Fset_buffer` (`src/buffer.c`):
    ///
    /// ```c
    ///   buffer = Fget_buffer (buffer_or_name);
    ///   if (NILP (buffer)) nsberror (buffer_or_name);
    ///   if (!BUFFER_LIVE_P (XBUFFER (buffer))) error ("Selecting deleted buffer");
    ///   set_buffer_internal (XBUFFER (buffer));
    /// ```
    ///
    /// The three failures are distinct and were one message here before: a
    /// non-string non-buffer is `(wrong-type-argument stringp X)` from
    /// `get_buffer`, an unknown *name* is `No buffer named NAME`, and a killed
    /// buffer *object* is `Selecting deleted buffer`.
    pub fn set_buffer(&mut self, v: &Value) -> Result<Value, String> {
        let idx = self.get_buffer(v)?.ok_or_else(|| self.nsberror(v))?;
        if self.buffers[idx].name.is_none() {
            return Err("error: Selecting deleted buffer".to_string());
        }
        self.current = idx;
        Ok(self.buffers[idx].self_obj.clone())
    }
    /// `(kill-buffer &optional BUFFER)` — mark BUFFER (default current) dead.
    /// Returns t if a live buffer was killed, nil otherwise.
    pub fn kill_buffer(&mut self, v: Option<&Value>) -> Value {
        let idx = match v {
            Some(v) if el_truthy(v) => match self.resolve_buffer(v) {
                Some(i) => i,
                None => return Value::Undef,
            },
            _ => self.current,
        };
        if self.buffers[idx].name.is_none() {
            return Value::Undef;
        }
        // Clear the slot's contents but keep it so the object stays resolvable
        // (as a killed buffer). If the current buffer is killed, fall back to the
        // first live buffer (Emacs would switch to another buffer).
        let b = &mut self.buffers[idx];
        b.name = None;
        b.text.clear();
        b.props.clear();
        b.prop_bounds.clear();
        b.has_intervals = false;
        b.locals.clear();
        b.se_markers.clear();
        b.restrict_stack.clear();
        // The text is gone, so every position field has to go back to BEG with
        // it — `reset_buffer` does exactly this in Emacs:
        //
        // ```c
        //   b->pt = BEG;  b->begv = BEG;  b->zv = BEG;
        // ```
        //
        // Leaving them stale broke `EditBuffer::point`'s documented invariant
        // ("always kept within `[begv, zv]`"): after `(insert "hello")
        // (kill-buffer)` point was 6 in a zero-length buffer, and the next
        // `buffer-substring` sliced `text[..5]` and aborted the process.
        b.point = 1;
        b.begv = 1;
        b.zv = 1;
        // Detach every marker that pointed into the killed buffer.
        for mk in b.markers.drain(..) {
            let mut md = mk.borrow_mut();
            md.buffer = None;
            md.pos = 0;
        }
        // `replace_buffer_in_windows`, then `Fset_buffer (Fother_buffer (…))`
        // when the killed buffer was current; `other-buffer` ends in
        // `get-scratch-buffer-create`, so a killed buffer never stays current.
        let fallback = |h: &mut Self| match crate::window::other_buffer(h, Some(idx), false) {
            Some(b) => b,
            None => {
                let handle = h.new_buffer("*scratch*".to_string());
                h.buffer_slot(&handle).expect("fresh buffer slot")
            }
        };
        if self.windows.iter().any(|w| w.buffer == Some(idx)) {
            let replacement = fallback(self);
            crate::window::replace_buffer_in_windows(self, idx, replacement);
        }
        if self.current == idx {
            self.current = fallback(self);
        }
        let f = self.selected_frame;
        self.frames[f].buffer_list.retain(|&x| x != idx);
        Value::Bool(true)
    }
    /// `(rename-buffer NEWNAME &optional UNIQUE)` — rename the current buffer.
    /// Returns the name actually given. Port of `Frename_buffer` (`src/buffer.c`):
    ///
    /// ```c
    ///   if (SCHARS (newname) == 0)
    ///     error ("Empty string is invalid as a buffer name");
    ///   tem = Fget_buffer (newname);
    ///   if (!NILP (tem))
    ///     {
    ///       if (NILP (unique) && XBUFFER (tem) == current_buffer)
    ///         return BVAR (current_buffer, name);
    ///       if (!NILP (unique))
    ///         newname = Fgenerate_new_buffer_name (newname,
    ///                                              BVAR (current_buffer, name));
    ///       else
    ///         error ("Buffer name `%s' is in use", SDATA (newname));
    ///     }
    /// ```
    ///
    /// UNIQUE is not decoration: `(rename-buffer NAME t)` on a taken NAME is the
    /// documented way to free NAME up, and it stays meaningful even when the
    /// current buffer *already* holds NAME (IGNORE is the current name, so the
    /// `<N>` loop can hand it straight back — hence `(rename-buffer "s2" t)`
    /// answering `"s2"`, not `"s2<2>"`).
    pub fn rename_buffer(&mut self, newname: &str, unique: bool) -> Result<Value, String> {
        if newname.is_empty() {
            return Err("error: Empty string is invalid as a buffer name".to_string());
        }
        let mut newname = newname.to_string();
        if let Some(other) = self.find_buffer_by_name(&newname) {
            if unique {
                let ignore = self.buffers[self.current].name.clone();
                newname = self.generate_new_buffer_name(&newname, ignore.as_deref());
            } else if other == self.current {
                return Ok(self.new_string(newname));
            } else {
                // The C is `error ("Buffer name `%s' is in use", …)`, and `error`
                // runs its template through `format-message`, so Emacs 30.2 (default
                // `text-quoting-style' of `curve') reports curved quotes here.
                return Err(format!(
                    "error: Buffer name \u{2018}{newname}\u{2019} is in use"
                ));
            }
        }
        self.buffers[self.current].name = Some(newname.clone());
        Ok(self.new_string(newname))
    }
    /// Open the buffer `load` reads a file through, and make it the *only* live
    /// ` *load*`-family buffer for this load.
    ///
    /// `load-with-code-conversion` (mule.el) does `(generate-new-buffer " *load*")`,
    /// `insert-file-contents` into it, evaluates the file with the *original*
    /// buffer current, then kills it in an `unwind-protect`. `top_level` selects
    /// between the two callers:
    ///
    /// - `true` (the `elisp FILE` entry point) reuses the reserved slot, so the
    ///   name is exactly ` *load*` and no arena object is allocated — the cache-hit
    ///   and cache-miss paths must agree on every handle.
    /// - `false` (a nested `(load …)`) allocates a fresh buffer, so its name goes
    ///   through `generate_new_buffer_name`, which for a hidden name already taken
    ///   answers ` *load*-NNNNNN`, exactly as Emacs does.
    ///
    /// Point stays at 1 (where `insert-file-contents` leaves it). Emacs's ` *load*`
    /// point is the reader's *current* position, which elisprs cannot reproduce:
    /// it reads every top-level form before running any of them, so there is no
    /// meaningful "read is here" position while the file's own code observes it.
    pub fn open_load_buffer(&mut self, src: &str, top_level: bool) -> usize {
        let idx = if top_level {
            let idx = self.load_buf;
            self.buffers[idx].name = Some(" *load*".to_string());
            self.buffer_order_seq += 1;
            self.buffers[idx].list_order = self.buffer_order_seq;
            idx
        } else {
            let name = self.generate_new_buffer_name(" *load*", None);
            let handle = self.get_buffer_create(&name);
            self.buffer_slot(&handle).expect("fresh load buffer slot")
        };
        let text: Vec<char> = src.chars().collect();
        let len = text.len();
        let b = &mut self.buffers[idx];
        b.props = vec![Value::Undef; len];
        b.prop_bounds.clear();
        b.text = text;
        b.point = 1;
        b.begv = 1;
        b.zv = len + 1;
        idx
    }
    /// The top-level ` *load*` buffer's object (see `open_load_buffer`).
    pub fn load_buffer_object(&self) -> Value {
        self.buffers[self.load_buf].self_obj.clone()
    }
    /// The buffer object for slot `idx` (used to kill a load buffer afterward).
    pub fn buffer_object(&self, idx: usize) -> Value {
        self.buffers[idx].self_obj.clone()
    }
    /// The live buffer slots in `(buffer-list)` order (`Vbuffer_alist`).
    pub fn buffer_order(&self) -> Vec<usize> {
        let mut live: Vec<usize> = (0..self.buffers.len())
            .filter(|&i| self.buffers[i].name.is_some())
            .collect();
        live.sort_by_key(|&i| self.buffers[i].list_order);
        live
    }
    /// `(buffer-list)` — live buffer objects, most recently recorded first.
    pub fn buffer_list(&mut self) -> Value {
        let items: Vec<Value> = self
            .buffer_order()
            .into_iter()
            .map(|i| self.buffers[i].self_obj.clone())
            .collect();
        self.list_from(items)
    }

    // ── text mutation (marker-adjusting) ─────────────────────────────────────
    /// Apply an insertion of `len` chars at 1-based `pos` in the current buffer to
    /// every marker-like position (begv/zv/mark and the save stacks). Point is
    /// handled by the caller.
    fn adjust_for_insert(&mut self, pos: usize, len: usize) {
        let cur = self.current;
        for w in self.windows.iter_mut().filter(|w| w.buffer == Some(cur)) {
            adj_ins(&mut w.pointm, pos, len, false);
            adj_ins(&mut w.old_pointm, pos, len, false);
            adj_ins(&mut w.start, pos, len, false);
        }
        let b = &mut self.buffers[self.current];
        adj_ins(&mut b.begv, pos, len, false);
        adj_ins(&mut b.zv, pos, len, true);
        for m in b.se_markers.iter_mut() {
            adj_ins(m, pos, len, false);
        }
        for (lo, hi) in b.restrict_stack.iter_mut() {
            adj_ins(lo, pos, len, false);
            adj_ins(hi, pos, len, true);
        }
        for mk in b.markers.iter() {
            let mut md = mk.borrow_mut();
            let ins_type = md.insertion_type;
            adj_ins(&mut md.pos, pos, len, ins_type);
        }
        // An overlay's two ends advance independently: FRONT-ADVANCE decides
        // whether text inserted at the start lands outside it, REAR-ADVANCE
        // whether text inserted at the end lands inside it.
        for ov in b.overlays.iter() {
            let mut od = ov.borrow_mut();
            let (fa, ra) = (od.front_advance, od.rear_advance);
            adj_ins(&mut od.start, pos, len, fa);
            adj_ins(&mut od.end, pos, len, ra);
        }
    }
    /// Apply a deletion of `[from, to)` in the current buffer to every marker-like
    /// position, including point.
    fn adjust_for_delete(&mut self, from: usize, to: usize) {
        let cur = self.current;
        for w in self.windows.iter_mut().filter(|w| w.buffer == Some(cur)) {
            adj_del(&mut w.pointm, from, to);
            adj_del(&mut w.old_pointm, from, to);
            adj_del(&mut w.start, from, to);
        }
        let b = &mut self.buffers[self.current];
        adj_del(&mut b.point, from, to);
        adj_del(&mut b.begv, from, to);
        adj_del(&mut b.zv, from, to);
        for m in b.se_markers.iter_mut() {
            adj_del(m, from, to);
        }
        for (lo, hi) in b.restrict_stack.iter_mut() {
            adj_del(lo, from, to);
            adj_del(hi, from, to);
        }
        for mk in b.markers.iter() {
            adj_del(&mut mk.borrow_mut().pos, from, to);
        }
        for ov in b.overlays.iter() {
            let mut od = ov.borrow_mut();
            adj_del(&mut od.start, from, to);
            adj_del(&mut od.end, from, to);
        }
    }
    /// buffer.c `Fbarf_if_buffer_read_only`, as insdel.c
    /// `prepare_to_modify_buffer_1` calls it before every change: a non-nil
    /// `buffer-read-only` with `inhibit-read-only` nil signals
    /// `(buffer-read-only BUFFER)`. Callers check only when the change is
    /// non-empty, because Emacs returns before preparing an empty one.
    pub fn barf_if_read_only(&mut self) -> Result<(), String> {
        let set = |h: &Self, name: &str| {
            h.find_symbol(name)
                .and_then(|s| h.get_value(&s).ok())
                .is_some_and(|v| el_truthy(&v))
        };
        if !set(self, "buffer-read-only") || set(self, "inhibit-read-only") {
            return Ok(());
        }
        let buf = self.current_buffer();
        let msg = format!("buffer-read-only: {}", self.print(&buf, true));
        let sym = self.intern("buffer-read-only");
        let data = self.list_from(vec![buf]);
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        Err(msg)
    }
    /// Count a change to LEN characters of the current buffer's text
    /// (`insert_1_both` / `del_range_2`: `modiff_incr`, then `CHARS_MODIFF = MODIFF`).
    pub fn note_text_change(&mut self, len: usize) {
        let m = &mut self.buffers[self.current].mods;
        m.incr(len);
        m.chars_modiff = m.modiff;
    }
    /// Count a text-property change in buffer BI (`modify_text_properties`:
    /// `MODIFF` advances by one, `CHARS_MODIFF` stays).
    pub fn note_prop_change(&mut self, bi: usize) {
        self.buffers[bi].mods.incr(1);
    }
    // ── undo (undo.c) ────────────────────────────────────────────────────────
    /// The current buffer's `buffer-undo-list`.
    fn undo_list(&mut self) -> Value {
        let sym = self.intern("buffer-undo-list");
        self.get_value(&sym).unwrap_or(Value::Undef)
    }
    fn set_undo_list(&mut self, v: Value) {
        let sym = self.intern("buffer-undo-list");
        let _ = self.set_value(&sym, v);
    }
    /// Whether undo is recorded in the current buffer (`undo_list` is not t).
    fn undo_enabled(&mut self) -> bool {
        !matches!(self.undo_list(), Value::Bool(true))
    }
    fn push_undo(&mut self, entry: Value) {
        let list = self.undo_list();
        let list = self.cons(entry, list);
        self.set_undo_list(list);
    }
    /// `record_first_change`: `(t . VISITED-MODTIME)`; a buffer visiting no
    /// file has modtime 0.
    /// `record_first_change` when undo is recorded in the current buffer.
    pub(crate) fn record_first_change_if_undo(&mut self) {
        if self.undo_enabled() {
            self.record_first_change();
        }
    }
    pub(crate) fn record_first_change(&mut self) {
        let t = Value::Bool(true);
        let entry = self.cons(t, Value::Int(0));
        self.push_undo(entry);
    }
    /// `record_point` for a change that will leave point at BEG.
    fn record_point(&mut self, beg: usize) {
        let inhibit = self.intern("undo-inhibit-record-point");
        if el_truthy(&self.get_value(&inhibit).unwrap_or(Value::Undef)) {
            return;
        }
        let list = self.undo_list();
        let at_boundary = match self.obj(&list) {
            Some(Obj::Cons(car, _)) => el_nil(car),
            _ => true,
        };
        let m = &self.buffers[self.current].mods;
        if m.modiff <= m.save_modiff {
            self.record_first_change();
        }
        if at_boundary
            && self.buffer_before_last_command_or_undo == Some(self.current)
            && self.point_before_last_command_or_undo != Some(beg)
        {
            if let Some(p) = self.point_before_last_command_or_undo {
                self.push_undo(Value::Int(p as i64));
            }
        }
    }
    /// `record_insert`: LEN characters about to be inserted at BEG, merged into
    /// an immediately preceding `(BEG . END)` entry that ends at BEG.
    pub fn record_insert(&mut self, beg: usize, len: usize) {
        if !self.undo_enabled() {
            return;
        }
        self.record_point(beg);
        let list = self.undo_list();
        if let Some(Obj::Cons(elt, _)) = self.obj(&list) {
            let elt = elt.clone();
            if let Some(Obj::Cons(Value::Int(_), Value::Int(end))) = self.obj(&elt) {
                if *end == beg as i64 {
                    if let Value::Obj(id) = elt {
                        if let Some(Obj::Cons(_, cdr)) = self.arena.get_mut(id as usize) {
                            *cdr = Value::Int((beg + len) as i64);
                        }
                    }
                    return;
                }
            }
        }
        let entry = self.cons(Value::Int(beg as i64), Value::Int((beg + len) as i64));
        self.push_undo(entry);
    }
    /// The text `[from, to)` of the current buffer as a string carrying its
    /// text properties (`make_buffer_string` with PROPS).
    fn buffer_string_with_props(&mut self, from: usize, to: usize) -> Value {
        let text: String = self.buffers[self.current].text[from - 1..to - 1]
            .iter()
            .collect();
        let plists: Vec<Value> = self.buffers[self.current].props[from - 1..to - 1].to_vec();
        let (out, arc) = self.new_string_keyed(text);
        if plists.iter().any(el_truthy) {
            let plists = self.copy_plist_runs(plists);
            self.string_set_props_vec(&arc, plists);
        }
        out
    }
    /// `record_delete` of the text `[from, to)`, about to be deleted, with the
    /// marker adjustments primitive-undo needs to restore markers inside it.
    pub fn record_delete(&mut self, from: usize, to: usize, record_markers: bool) {
        if !self.undo_enabled() {
            return;
        }
        let string = self.buffer_string_with_props(from, to);
        self.record_point(from);
        let pt = self.buffers[self.current].point;
        let sbeg = if pt == to {
            -(from as i64)
        } else {
            from as i64
        };
        if record_markers {
            // `BUF_MARKERS` is newest first.
            let markers: Vec<(Value, usize, bool)> = self.buffers[self.current]
                .markers
                .iter()
                .rev()
                .filter_map(|m| {
                    let md = m.borrow();
                    (from <= md.pos && md.pos <= to).then(|| (m.clone(), md.pos, md.insertion_type))
                })
                .filter_map(|(m, pos, itype)| self.marker_object_of(&m).map(|o| (o, pos, itype)))
                .collect();
            for (marker, pos, itype) in markers {
                let adjustment = (if itype { to } else { from }) as i64 - pos as i64;
                if adjustment != 0 {
                    let entry = self.cons(marker, Value::Int(adjustment));
                    self.push_undo(entry);
                }
            }
        }
        let entry = self.cons(string, Value::Int(sbeg));
        self.push_undo(entry);
    }
    /// `record_change`: LEN characters at BEG about to be replaced by as many.
    pub fn record_change(&mut self, beg: usize, len: usize) {
        self.record_delete(beg, beg + len, false);
        self.record_insert(beg, len);
    }
    /// `record_property_change`: PROP's old VALUE over LEN characters at BEG
    /// of buffer BI.
    pub fn record_property_change(
        &mut self,
        bi: usize,
        beg: usize,
        len: usize,
        prop: Value,
        value: Value,
    ) {
        let saved = self.current;
        self.current = bi;
        if self.undo_enabled() {
            let m = &self.buffers[bi].mods;
            if m.modiff <= m.save_modiff {
                self.record_first_change();
            }
            let tail = self.cons(Value::Int(beg as i64), Value::Int((beg + len) as i64));
            let tail = self.cons(value, tail);
            let tail = self.cons(prop, tail);
            let entry = self.cons(Value::Undef, tail);
            self.push_undo(entry);
        }
        self.current = saved;
    }
    /// `Fundo_boundary`.
    pub fn undo_boundary(&mut self) {
        if !self.undo_enabled() {
            return;
        }
        let list = self.undo_list();
        let head_nil = match self.obj(&list) {
            Some(Obj::Cons(car, _)) => el_nil(car),
            _ => true,
        };
        if !head_nil {
            let list = self.cons(Value::Undef, list);
            self.set_undo_list(list);
        }
        let cause = self.intern("undo-auto--last-boundary-cause");
        let explicit = self.intern("explicit");
        let _ = self.set_value(&cause, explicit);
        self.point_before_last_command_or_undo = Some(self.buffers[self.current].point);
        self.buffer_before_last_command_or_undo = Some(self.current);
    }

    /// Insert `chars` at point in the current buffer. `leave_after` puts point
    /// after the inserted text (the `insert` default); otherwise point is left at
    /// the start (`insert-file-contents`). Markers are adjusted per Emacs rules.
    pub fn cur_insert(&mut self, mut chars: Vec<char>, leave_after: bool) {
        self.cur_buf_ref().fit(&mut chars);
        let pos = self.buffers[self.current].point;
        let len = chars.len();
        if len == 0 {
            return;
        }
        self.record_insert(pos, len);
        self.note_text_change(len);
        let b = &mut self.buffers[self.current];
        b.text.splice((pos - 1)..(pos - 1), chars);
        // Plain insert gives the new characters nil properties (no inheritance).
        b.props
            .splice((pos - 1)..(pos - 1), std::iter::repeat_n(Value::Undef, len));
        self.shift_prop_bounds_for_insert(pos - 1, len);
        self.adjust_for_insert(pos, len);
        self.buffers[self.current].point = if leave_after { pos + len } else { pos };
    }
    /// `insert-before-markers`: like `cur_insert` (leaving point after), but every
    /// marker sitting exactly at the insertion point is relocated *after* the new
    /// text regardless of its insertion type (Emacs `insert_before_markers`).
    pub fn cur_insert_before_markers(&mut self, mut chars: Vec<char>) {
        self.cur_buf_ref().fit(&mut chars);
        let pos = self.buffers[self.current].point;
        let len = chars.len();
        if len == 0 {
            return;
        }
        self.record_insert(pos, len);
        self.note_text_change(len);
        let b = &mut self.buffers[self.current];
        b.text.splice((pos - 1)..(pos - 1), chars);
        b.props
            .splice((pos - 1)..(pos - 1), std::iter::repeat_n(Value::Undef, len));
        self.shift_prop_bounds_for_insert(pos - 1, len);
        self.adjust_for_insert(pos, len);
        // Bump any live marker that ended up exactly at the insertion point.
        for mk in self.buffers[self.current].markers.iter() {
            let mut md = mk.borrow_mut();
            if md.pos == pos {
                md.pos = pos + len;
            }
        }
        self.buffers[self.current].point = pos + len;
    }
    /// Delete the region `[from, to)` (1-based, `from <= to`) from the current
    /// buffer, adjusting point and all markers.
    pub fn cur_delete(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        self.record_delete(from, to, true);
        self.note_text_change(to - from);
        if to - from == self.buffers[self.current].text.len() {
            self.buffers[self.current].has_intervals = false;
        }
        let b = &mut self.buffers[self.current];
        b.text.drain((from - 1)..(to - 1));
        b.props.drain((from - 1)..(to - 1));
        let (lo, hi) = ((from - 1) as u32, (to - 1) as u32);
        b.prop_bounds.retain(|&p| p <= lo || p >= hi);
        for p in &mut b.prop_bounds {
            if *p >= hi {
                *p -= hi - lo;
            }
        }
        self.adjust_for_delete(from, to);
    }
    /// `(narrow-to-region BEG END)` on the current buffer: clamp `begv`/`zv` to the
    /// region and pull point inside it.
    pub fn narrow(&mut self, beg: usize, end: usize) {
        let (lo, hi) = if beg <= end { (beg, end) } else { (end, beg) };
        let b = &mut self.buffers[self.current];
        let maxzv = b.text.len() + 1;
        b.begv = lo.clamp(1, maxzv);
        b.zv = hi.clamp(1, maxzv);
        b.point = b.point.clamp(b.begv, b.zv);
    }
    /// `(widen)` — remove any narrowing on the current buffer.
    pub fn widen(&mut self) {
        let b = &mut self.buffers[self.current];
        b.begv = 1;
        b.zv = b.text.len() + 1;
    }

    // ── markers ──────────────────────────────────────────────────────────────
    /// `(mark-marker)`: the current buffer's mark, one marker object for the
    /// buffer's lifetime.
    pub fn mark_marker(&mut self) -> Value {
        let cur = self.current;
        if !self.is_marker(&self.buffers[cur].mark) {
            let m = self.alloc_marker(None, 0, false);
            self.buffers[cur].mark = m;
        }
        self.buffers[cur].mark.clone()
    }
    /// The position of the current buffer's mark, or `None` when it is unset.
    pub fn mark_pos(&self) -> Option<usize> {
        self.marker_position(&self.buffers[self.current].mark)
    }
    /// Allocate an `Obj::Marker`; when it points into a buffer, register it in
    /// that buffer's live-marker list so edits keep it up to date.
    pub fn alloc_marker(&mut self, buffer: Option<usize>, pos: usize, itype: bool) -> Value {
        let md = Rc::new(RefCell::new(MarkerData {
            buffer,
            pos,
            insertion_type: itype,
        }));
        if let Some(bi) = buffer {
            self.buffers[bi].markers.push(md.clone());
        }
        self.alloc(Obj::Marker(md))
    }
    /// The marker object whose cell is M (a scan of the heap: markers keep no
    /// back-pointer to their object).
    fn marker_object_of(&self, m: &Rc<RefCell<MarkerData>>) -> Option<Value> {
        self.arena
            .iter()
            .position(|o| matches!(o, Obj::Marker(x) if Rc::ptr_eq(x, m)))
            .map(|i| Value::Obj(i as u32))
    }
    /// The shared marker cell behind V, if V is a marker.
    fn marker_rc(&self, v: &Value) -> Option<Rc<RefCell<MarkerData>>> {
        match self.obj(v) {
            Some(Obj::Marker(m)) => Some(m.clone()),
            _ => None,
        }
    }
    /// `(markerp V)`.
    pub fn is_marker(&self, v: &Value) -> bool {
        matches!(self.obj(v), Some(Obj::Marker(_)))
    }
    /// `(marker-position M)` — 1-based position, or `None` for a detached marker.
    pub fn marker_position(&self, v: &Value) -> Option<usize> {
        let m = self.marker_rc(v)?;
        let md = m.borrow();
        md.buffer.map(|_| md.pos)
    }
    /// `(marker-buffer M)` — the buffer's object handle, or `None` when detached.
    pub fn marker_buffer(&self, v: &Value) -> Option<Value> {
        let m = self.marker_rc(v)?;
        let bi = m.borrow().buffer?;
        Some(self.buffers[bi].self_obj.clone())
    }
    /// `(marker-insertion-type M)`.
    pub fn marker_insertion_type(&self, v: &Value) -> Option<bool> {
        Some(self.marker_rc(v)?.borrow().insertion_type)
    }
    /// `(set-marker-insertion-type M TYPE)`.
    pub fn set_marker_insertion_type(&mut self, v: &Value, itype: bool) {
        if let Some(m) = self.marker_rc(v) {
            m.borrow_mut().insertion_type = itype;
        }
    }
    /// Coerce a value to a buffer position: an integer/float is itself; a marker
    /// yields its position (`None` when detached); anything else `None`.
    pub fn as_position(&self, v: &Value) -> Option<i64> {
        match v {
            Value::Int(n) => Some(*n),
            Value::Float(f) => Some(*f as i64),
            _ => self.marker_position(v).map(|p| p as i64),
        }
    }
    /// Point MARKER at `(buffer, pos)` — or detach it when `buffer` is `None` —
    /// moving it between buffer registries. `pos` is clamped to `[1, size+1]`.
    pub fn set_marker_to(
        &mut self,
        marker: &Value,
        buffer: Option<usize>,
        pos: usize,
    ) -> Result<(), String> {
        let m = self.marker_rc(marker).ok_or("set-marker: not a marker")?;
        let old_buf = m.borrow().buffer;
        if let Some(ob) = old_buf {
            if let Some(b) = self.buffers.get_mut(ob) {
                b.markers.retain(|x| !Rc::ptr_eq(x, &m));
            }
        }
        match buffer {
            None => {
                let mut md = m.borrow_mut();
                md.buffer = None;
                md.pos = 0;
            }
            Some(bi) => {
                let size = self.buffers[bi].text.len();
                let p = pos.clamp(1, size + 1);
                {
                    let mut md = m.borrow_mut();
                    md.buffer = Some(bi);
                    md.pos = p;
                }
                self.buffers[bi].markers.push(m.clone());
            }
        }
        Ok(())
    }
    /// Two markers are `equal` when they share a buffer and position (Emacs
    /// `Fequal` on markers).
    pub fn markers_equal(&self, a: &Value, b: &Value) -> bool {
        match (self.marker_rc(a), self.marker_rc(b)) {
            (Some(x), Some(y)) => {
                let (xa, xb) = (x.borrow(), y.borrow());
                xa.buffer == xb.buffer && xa.pos == xb.pos
            }
            _ => false,
        }
    }

    // ── text properties ──────────────────────────────────────────────────────
    /// `plist-get` with `eq` key comparison (the `get-text-property` default).
    pub fn plist_get_eq(&self, plist: &Value, prop: &Value) -> Value {
        let mut cur = plist.clone();
        while let Some(Obj::Cons(k, d)) = self.obj(&cur) {
            let k = k.clone();
            let rest = d.clone();
            let (val, rest2) = match self.obj(&rest) {
                Some(Obj::Cons(v, d2)) => (v.clone(), d2.clone()),
                _ => return Value::Undef,
            };
            if self.values_eq(&k, prop) {
                return val;
            }
            cur = rest2;
        }
        Value::Undef
    }
    /// The property plist at absolute char index `idx0` in the current buffer.
    pub fn buffer_plist_at(&self, idx0: usize) -> Value {
        self.cur_buf_ref()
            .props
            .get(idx0)
            .cloned()
            .unwrap_or(Value::Undef)
    }
    /// Overwrite the property plist at absolute char index `idx0` in the current
    /// buffer (used by `insert` to carry an inserted string's text properties).
    pub fn buffer_set_plist_at(&mut self, idx0: usize, plist: Value) {
        if el_truthy(&plist) {
            self.buffers[self.current].has_intervals = true;
        }
        if let Some(slot) = self.buffers[self.current].props.get_mut(idx0) {
            *slot = plist;
        }
    }
    /// The property plist at absolute char index `idx0` in buffer `bi`.
    pub fn buffer_plist_at_idx(&self, bi: usize, idx0: usize) -> Value {
        self.buffers[bi]
            .props
            .get(idx0)
            .cloned()
            .unwrap_or(Value::Undef)
    }
    /// The `(point-min, point-max)` bounds of buffer `bi`.
    pub fn buffer_begv_zv(&self, bi: usize) -> (usize, usize) {
        let b = &self.buffers[bi];
        (b.begv, b.zv)
    }
    /// After `len` characters were spliced into the buffer's plists at char index
    /// `at`: boundaries past it move up, and — as `graft_intervals_into_buffer`
    /// does for text with no intervals of its own — the new text becomes an
    /// interval of its own when the buffer has intervals at all.
    fn shift_prop_bounds_for_insert(&mut self, at: usize, len: usize) {
        let has = self.buffers[self.current].has_intervals;
        let b = &mut self.buffers[self.current];
        for p in &mut b.prop_bounds {
            if *p as usize > at {
                *p += len as u32;
            }
        }
        if has {
            let total = b.props.len();
            for edge in [at, at + len] {
                if edge > 0 && edge < total {
                    let e = edge as u32;
                    if let Err(i) = b.prop_bounds.binary_search(&e) {
                        b.prop_bounds.insert(i, e);
                    }
                }
            }
        }
    }
    /// Run an interval operation over buffer BI's plists and boundaries.
    pub(crate) fn buffer_tp<T>(
        &mut self,
        bi: usize,
        f: impl FnOnce(&mut Self, &mut Vec<Value>, &mut Vec<u32>) -> T,
    ) -> T {
        let mut props = std::mem::take(&mut self.buffers[bi].props);
        let mut bounds = std::mem::take(&mut self.buffers[bi].prop_bounds);
        let r = f(self, &mut props, &mut bounds);
        self.buffers[bi].props = props;
        self.buffers[bi].prop_bounds = bounds;
        r
    }
    /// `add-text-properties` on the current buffer over char indices `[s0, e0)`.
    pub fn buffer_add_props(
        &mut self,
        s0: usize,
        e0: usize,
        pairs: &[(Value, Value)],
        set_type: crate::textprop::SetType,
    ) -> bool {
        let bi = self.current;
        self.buffers[bi].has_intervals |= s0 < e0;
        self.buffer_tp(bi, |h, props, bounds| {
            let end = e0.min(props.len());
            h.tp_add(props, bounds, s0, end, pairs, set_type)
        })
    }
    /// `put-text-property` on the current buffer over char indices `[s0, e0)`.
    pub fn buffer_put_prop(&mut self, s0: usize, e0: usize, prop: &Value, val: &Value) {
        self.buffer_add_props(
            s0,
            e0,
            &[(prop.clone(), val.clone())],
            crate::textprop::SetType::Replace,
        );
    }
    /// `set-text-properties` on the current buffer: `[s0, e0)` becomes one
    /// interval holding a copy of PLIST.
    pub fn buffer_set_props(&mut self, s0: usize, e0: usize, plist: &Value) {
        let bi = self.current;
        self.buffers[bi].has_intervals |= s0 < e0;
        self.buffer_tp(bi, |h, props, bounds| {
            let end = e0.min(props.len());
            h.tp_set(props, bounds, s0, end, plist);
        });
    }
    /// `remove-text-properties` on the current buffer.
    pub fn buffer_remove_props(&mut self, s0: usize, e0: usize, names: &[Value]) -> bool {
        let bi = self.current;
        self.buffer_tp(bi, |h, props, bounds| {
            let end = e0.min(props.len());
            h.tp_remove(props, bounds, s0, end, names)
        })
    }
    /// `remove-text-properties` of one property on the current buffer.
    pub fn buffer_remove_prop(&mut self, s0: usize, e0: usize, prop: &Value) {
        self.buffer_remove_props(s0, e0, std::slice::from_ref(prop));
    }

    /// The per-char property plists registered for string S, or `None` when it has
    /// none (or a stale/reused pointer — the `Weak` guard rejects that).
    pub fn string_props_vec(&self, s: &Arc<String>) -> Option<Vec<Value>> {
        let key = Arc::as_ptr(s) as usize;
        let (weak, props, _) = self.string_props.get(&key)?;
        weak.upgrade().filter(|a| Arc::as_ptr(a) as usize == key)?;
        Some(props.clone())
    }
    /// The recorded interval boundaries of string S (see [`crate::textprop`]).
    pub fn string_bounds_vec(&self, s: &Arc<String>) -> Vec<u32> {
        let key = Arc::as_ptr(s) as usize;
        match self.string_props.get(&key) {
            Some((weak, _, bounds))
                if weak
                    .upgrade()
                    .is_some_and(|a| Arc::as_ptr(&a) as usize == key) =>
            {
                bounds.clone()
            }
            _ => Vec::new(),
        }
    }
    /// S's intervals as `(START, END, PLIST)`, nil-plist runs included.
    pub fn string_intervals(&self, s: &Arc<String>) -> Vec<(usize, usize, Value)> {
        let Some(props) = self.string_props_vec(s) else {
            return Vec::new();
        };
        let bounds = self.string_bounds_vec(s);
        self.tp_runs(&props, &bounds)
            .into_iter()
            .map(|(a, b)| (a, b, props[a].clone()))
            .collect()
    }
    /// The property plist at char index `idx0` of string S.
    pub fn string_plist_at(&self, s: &Arc<String>, idx0: usize) -> Value {
        self.string_props_vec(s)
            .and_then(|v| v.get(idx0).cloned())
            .unwrap_or(Value::Undef)
    }
    /// Drop any per-char plists registered for string S, making it a plain
    /// unpropertized string — what `substring-no-properties` returns.
    pub fn string_clear_props(&mut self, s: &Arc<String>) {
        self.string_props.remove(&(Arc::as_ptr(s) as usize));
    }
    /// Install (replacing any existing) the per-char plists for string S.
    pub fn string_set_props_vec(&mut self, s: &Arc<String>, vec: Vec<Value>) {
        let key = Arc::as_ptr(s) as usize;
        self.string_props
            .insert(key, (Arc::downgrade(s), vec, Vec::new()));
    }
    /// Install the plists and the interval boundaries of string S.
    pub fn string_set_props_bounded(&mut self, s: &Arc<String>, vec: Vec<Value>, bounds: Vec<u32>) {
        let key = Arc::as_ptr(s) as usize;
        self.string_props
            .insert(key, (Arc::downgrade(s), vec, bounds));
    }
    /// The property vec for S, creating an all-nil one of the right length if the
    /// string has none registered yet.
    fn string_props_or_new(&self, s: &Arc<String>) -> Vec<Value> {
        self.string_props_vec(s)
            .unwrap_or_else(|| vec![Value::Undef; s.chars().count()])
    }
    /// intervals.c `copy_properties`: text copied into a new string or between
    /// a buffer and a string takes a fresh copy (`Fcopy_sequence`) of each
    /// interval's plist, so the result never shares a plist with its source. A
    /// run of characters holding the same plist is one interval and shares one
    /// copy.
    pub fn copy_plist_runs(&mut self, plists: Vec<Value>) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::with_capacity(plists.len());
        for (i, p) in plists.iter().enumerate() {
            if !el_truthy(p) {
                out.push(Value::Undef);
            } else if i > 0 && self.values_eq(&plists[i - 1], p) {
                out.push(out[i - 1].clone());
            } else {
                let items = self.list_vec(p).unwrap_or_default();
                out.push(self.list_from(items));
            }
        }
        out
    }
    /// Carry text properties onto a freshly-built string.
    ///
    /// `pieces` names, for each run of the result in order, the source string it
    /// came from and the char index it starts at inside that source. A run whose
    /// source has no properties contributes nils, and a result with no propertized
    /// piece at all registers nothing — an unpropertized string must stay one, or
    /// every `concat` would allocate a plist vector.
    ///
    /// This is what makes `(concat (propertize "a" 'face 'bold) "b")` keep the
    /// face on its first character, the way Emacs's interval trees do: the
    /// properties are per-character, so they follow the characters wherever a
    /// builtin copies them.
    pub fn string_carry_props(
        &mut self,
        out: &Arc<String>,
        pieces: &[(Option<Arc<String>>, usize, usize)],
    ) {
        self.string_carry_props_ordered(out, pieces, false);
    }

    /// `copy_text_properties` as `substring` and `concat` call it: each source
    /// interval's plist reaches the new string with its PAIRS in reverse order
    /// (measured, GNU Emacs 31.1: `(substring (propertize "abc" 'a 1 'b 2) 0)`
    /// prints `(b 2 a 1)`). `copy-sequence` and `upcase` copy the interval tree
    /// and keep the order, so they stay on `string_carry_props`.
    pub fn string_copy_props(
        &mut self,
        out: &Arc<String>,
        pieces: &[(Option<Arc<String>>, usize, usize)],
    ) {
        self.string_carry_props_ordered(out, pieces, true);
    }

    fn string_carry_props_ordered(
        &mut self,
        out: &Arc<String>,
        pieces: &[(Option<Arc<String>>, usize, usize)],
        reverse_pairs: bool,
    ) {
        let total: usize = pieces.iter().map(|p| p.2).sum();
        let mut vec: Vec<Value> = vec![Value::Undef; total];
        let mut bounds: Vec<u32> = Vec::new();
        let mut any = false;
        let mut at = 0;
        for (src, start, len) in pieces {
            if let Some(s) = src {
                if let Some(props) = self.string_props_vec(s) {
                    let sb = self.string_bounds_vec(s);
                    // One fresh copy of the plist per source interval, shared
                    // by every character of it (`copy_properties`).
                    for (rs, re) in self.tp_runs(&props, &sb) {
                        if re <= *start || rs >= start + len || !el_truthy(&props[rs]) {
                            continue;
                        }
                        any = true;
                        let mut items = self.list_vec(&props[rs]).unwrap_or_default();
                        if reverse_pairs {
                            items = items.chunks(2).rev().flatten().cloned().collect();
                        }
                        let copy = self.list_from(items);
                        let a = rs.max(*start) - start + at;
                        let b = re.min(start + len) - start + at;
                        for slot in &mut vec[a..b] {
                            *slot = copy.clone();
                        }
                    }
                    self.tp_clip(&props, &sb, (*start, *len, at, total), &mut bounds);
                }
            }
            at += len;
        }
        if any {
            self.string_set_props_bounded(out, vec, bounds);
        }
    }

    /// The whole of `src` as one piece, for a builtin that transforms a string
    /// character-for-character (`upcase`, `capitalize`) or copies it entire.
    pub fn string_carry_all(&mut self, out: &Arc<String>, src: &Arc<String>) {
        let len = src.chars().count();
        self.string_carry_props(out, &[(Some(Arc::clone(src)), 0, len)]);
    }

    /// `put-text-property` on string S over char indices `[s0, e0)`.
    pub fn string_put_prop(
        &mut self,
        s: &Arc<String>,
        s0: usize,
        e0: usize,
        prop: &Value,
        val: &Value,
    ) {
        self.string_add_props(
            s,
            s0,
            e0,
            &[(prop.clone(), val.clone())],
            crate::textprop::SetType::Replace,
        );
    }
    /// `add-text-properties` (and `add-face-text-property`, by SET_TYPE) on
    /// string S over `[s0, e0)`; true when a property changed.
    pub fn string_add_props(
        &mut self,
        s: &Arc<String>,
        s0: usize,
        e0: usize,
        pairs: &[(Value, Value)],
        set_type: crate::textprop::SetType,
    ) -> bool {
        let mut vec = self.string_props_or_new(s);
        let mut bounds = self.string_bounds_vec(s);
        let end = e0.min(vec.len());
        let changed = self.tp_add(&mut vec, &mut bounds, s0, end, pairs, set_type);
        self.string_set_props_bounded(s, vec, bounds);
        changed
    }
    /// `set-text-properties` on string S over `[s0, e0)`: one interval holding
    /// PLIST, or no intervals at all when PLIST is nil and the range is the
    /// whole string.
    pub fn string_set_props(&mut self, s: &Arc<String>, s0: usize, e0: usize, plist: &Value) {
        let len = s.chars().count();
        if !el_truthy(plist) && s0 == 0 && e0 >= len {
            self.string_clear_props(s);
            return;
        }
        let mut vec = self.string_props_or_new(s);
        let mut bounds = self.string_bounds_vec(s);
        let end = e0.min(vec.len());
        self.tp_set(&mut vec, &mut bounds, s0, end, plist);
        self.string_set_props_bounded(s, vec, bounds);
    }
    /// `remove-text-properties` / `remove-list-of-text-properties` on string S
    /// over `[s0, e0)`; true when a property was removed.
    pub fn string_remove_props(
        &mut self,
        s: &Arc<String>,
        s0: usize,
        e0: usize,
        names: &[Value],
    ) -> bool {
        // A string with no intervals is left alone (`validate_interval_range`
        // is soft for removal).
        let Some(mut vec) = self.string_props_vec(s) else {
            return false;
        };
        let mut bounds = self.string_bounds_vec(s);
        let end = e0.min(vec.len());
        let changed = self.tp_remove(&mut vec, &mut bounds, s0, end, names);
        self.string_set_props_bounded(s, vec, bounds);
        changed
    }
    /// `remove-text-properties` of one property on string S over `[s0, e0)`.
    pub fn string_remove_prop(&mut self, s: &Arc<String>, s0: usize, e0: usize, prop: &Value) {
        self.string_remove_props(s, s0, e0, std::slice::from_ref(prop));
    }
    /// Value comparison for merging text-property intervals: `eq` semantics, but
    /// strings also compare by content (adjacent cells that were given an
    /// `equal`-string property merge, matching Emacs's shared-string intervals).
    fn merge_val_eq(&self, a: &Value, b: &Value) -> bool {
        match (self.str_text(a), self.str_text(b)) {
            (Some(x), Some(y)) => x == y,
            _ => self.values_eq(a, b),
        }
    }
    /// True if PLIST A ⊆ PLIST B: every `(key value)` of A has an equal value in B
    /// (a nil value counts as absent). Used only for interval merging on print.
    fn plist_subset(&self, a: &Value, b: &Value) -> bool {
        let mut cur = a.clone();
        while let Some(Obj::Cons(k, d)) = self.obj(&cur) {
            let k = k.clone();
            let (v, rest2) = match self.obj(d) {
                Some(Obj::Cons(v, d2)) => (v.clone(), d2.clone()),
                _ => break,
            };
            let bv = self.plist_get_eq(b, &k);
            if !self.merge_val_eq(&bv, &v) {
                return false;
            }
            cur = rest2;
        }
        true
    }
    /// Structural plist equality (same key→value set, `eq` on values) — used to
    /// merge adjacent text-property intervals when printing a propertized string.
    pub(crate) fn plist_struct_eq(&self, a: &Value, b: &Value) -> bool {
        // An empty plist is not the same interval as one that names a property
        // whose value happens to be nil: `(propertize "ab" 'p nil)` followed by
        // an unpropertized character prints as two runs, not one. The subset
        // walk cannot see the difference — a key absent from a plist reads as
        // nil — so the emptiness is compared first.
        if el_truthy(a) != el_truthy(b) {
            return false;
        }
        self.plist_subset(a, b) && self.plist_subset(b, a)
    }
    /// The `#(...)` interval tail for a propertized string: maximal runs of chars
    /// sharing a (non-nil) property list, as ` START END (plist)` segments. Empty
    /// when the string carries no properties.
    fn string_prop_intervals(&self, s: &Arc<String>, depth: usize) -> String {
        let mut out = String::new();
        for (i, j, plist) in self.string_intervals(s) {
            if el_truthy(&plist) {
                out.push_str(&format!(
                    " {} {} {}",
                    i,
                    j,
                    self.print_inner(&plist, true, depth + 1)
                ));
            }
        }
        out
    }

    /// Resolve char `c` in char-table `ct` with Emacs `char_table_ref` fallback:
    /// the table's own char value; if nil, its `default`; if that is also nil and
    /// `parent` is a char-table, recurse into the parent. `ct` must be a
    /// `Value::Obj` pointing at an `Obj::CharTable`.
    pub fn char_table_ref(&self, ct: &Value, c: u32) -> Value {
        let mut cur = ct.clone();
        // Iterate the parent chain instead of recursing.
        loop {
            let Some(Obj::CharTable(t)) = self.obj(&cur) else {
                return Value::Undef;
            };
            let v = t.raw_get(c);
            if el_truthy(&v) {
                return v;
            }
            if el_truthy(&t.default) {
                return t.default.clone();
            }
            if matches!(self.obj(&t.parent), Some(Obj::CharTable(_))) {
                cur = t.parent.clone();
            } else {
                return Value::Undef;
            }
        }
    }

    /// The designator characters of the syntax codes, in code order — Emacs's
    /// `syntax_code_spec` (`src/syntax.c`) and the prelude's
    /// `--syntax-code-spec--`, which must stay the same string.
    const SYNTAX_CODE_SPEC: &'static [u8] = b" .w_()'\"$\\/<>@!|";

    /// The syntax table `(syntax-table)` would return: the current buffer's, or
    /// the standard one when the buffer has none. Read straight out of the two
    /// prelude variables rather than by calling elisp, because the caller is a
    /// regexp compile that can happen underneath any evaluation.
    fn current_syntax_table(&self) -> Value {
        let local = self
            .find_symbol("--current-syntax-table--")
            .and_then(|s| self.get_value(&s).ok());
        match local {
            Some(v) if el_truthy(&v) => v,
            _ => self
                .find_symbol("--standard-syntax-table--")
                .and_then(|s| self.get_value(&s).ok())
                .unwrap_or(Value::Undef),
        }
    }

    /// `SYNTAX (c)` in the current syntax table, as its designator character.
    pub fn syntax_class_of(&self, c: char) -> char {
        self.syntax_class_in(&self.current_syntax_table(), c as u32)
    }

    /// `SYNTAX (c)` in TABLE; an entry that is not a `(CODE . MATCH)` cons is
    /// class 0 (whitespace).
    fn syntax_class_in(&self, table: &Value, c: u32) -> char {
        let v = self.char_table_ref(table, c);
        let code = match self.obj(&v) {
            Some(Obj::Cons(Value::Int(n), _)) => (*n as u64 & 0xFFFF) as usize,
            _ => 0,
        };
        *Self::SYNTAX_CODE_SPEC.get(code).unwrap_or(&b' ') as char
    }

    /// A hash of everything `syntax_class_ranges` reads: which table is current
    /// and, down its parent chain, every table's runs, default and parent.  A
    /// compiled regexp that consulted the syntax table stays valid exactly while
    /// this value is unchanged, so the regexp cache can keep it instead of
    /// recompiling on every call.
    pub fn syntax_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let code_of = |v: &Value| match self.obj(v) {
            Some(Obj::Cons(Value::Int(n), m)) => (*n, if let Value::Int(m) = m { *m } else { -1 }),
            _ => (-1, -1),
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut cur = self.current_syntax_table();
        for _ in 0..64 {
            let Some(Obj::CharTable(t)) = self.obj(&cur) else {
                break;
            };
            if let Value::Obj(id) = cur {
                id.hash(&mut hasher);
            }
            code_of(&t.default).hash(&mut hasher);
            for (start, v) in t.runs() {
                start.hash(&mut hasher);
                code_of(&v).hash(&mut hasher);
            }
            cur = t.parent.clone();
        }
        hasher.finish()
    }

    /// Every character range whose syntax class in the current table is `class`
    /// (a `modify-syntax-entry` designator: `w`, `_`, `.`, `<`, `>`, …).
    ///
    /// This is what `\sC` needs. Emacs's regexp engine asks `SYNTAX (c) ==
    /// class` per character as it matches; elisprs translates to a `fancy_regex`
    /// pattern up front, so the same question has to be answered for the whole
    /// character space at compile time. That is cheap here because a `CharTable`
    /// stores a block tree (see [`CharTable`]), not 4M slots: the breakpoints
    /// of the table and of every table in its parent chain bound every place the
    /// answer can change.
    ///
    /// An entry that is not a `(CODE . MATCH)` cons counts as class 0
    /// (whitespace), which is what `SYNTAX` yields for an unset slot.
    pub fn syntax_class_ranges(&self, class: char) -> Vec<(u32, u32)> {
        let table = self.current_syntax_table();
        let mut breaks: Vec<u32> = vec![0];
        let mut cur = table.clone();
        for _ in 0..64 {
            let Some(Obj::CharTable(t)) = self.obj(&cur) else {
                break;
            };
            breaks.extend(t.runs().iter().map(|(s, _)| *s));
            cur = t.parent.clone();
        }
        breaks.sort_unstable();
        breaks.dedup();

        let class_at = |c: u32| self.syntax_class_in(&table, c);

        let mut out: Vec<(u32, u32)> = Vec::new();
        for (i, &lo) in breaks.iter().enumerate() {
            let hi = breaks.get(i + 1).map_or(MAX_CHAR, |n| n - 1);
            if class_at(lo) != class {
                continue;
            }
            // Runs are produced in ascending order, so a run abutting the
            // previous kept one just extends it.
            match out.last_mut() {
                Some(last) if last.1 + 1 == lo => last.1 = hi,
                _ => out.push((lo, hi)),
            }
        }
        out
    }

    /// The current buffer's category table (category.c `BVAR (current_buffer,
    /// category_table)`): the buffer-local `--current-category-table--`, else
    /// the standard table. Both are maintained by src/lisp/category-c.el.
    fn current_category_table(&self) -> Value {
        let local = self
            .find_symbol("--current-category-table--")
            .and_then(|s| self.get_value(&s).ok());
        match local {
            Some(v) if el_truthy(&v) => v,
            _ => self
                .find_symbol("--standard-category-table--")
                .and_then(|s| self.get_value(&s).ok())
                .unwrap_or(Value::Undef),
        }
    }

    /// Whether category set SET (a 128-element bool-vector) has CATEGORY —
    /// category.h `CATEGORY_MEMBER`.
    fn category_member(&self, set: &Value, category: u8) -> bool {
        matches!(self.obj(set), Some(Obj::BoolVector(bits))
                 if bits.get(category as usize).copied().unwrap_or(false))
    }

    /// Every character range whose category set in the current category table
    /// contains CATEGORY. This is what `\cC` needs, for the same reason
    /// [`Self::syntax_class_ranges`] exists: regex-emacs.c asks
    /// `CHAR_HAS_CATEGORY (c, cat)` per character while matching, and the
    /// translation has to answer for the whole character space up front.
    pub fn category_ranges(&self, category: u8) -> Vec<(u32, u32)> {
        let table = self.current_category_table();
        let Some(Obj::CharTable(t)) = self.obj(&table) else {
            return Vec::new();
        };
        let runs = t.runs();
        let mut out: Vec<(u32, u32)> = Vec::new();
        for (i, (lo, val)) in runs.iter().enumerate() {
            let hi = runs.get(i + 1).map_or(MAX_CHAR, |(n, _)| n - 1);
            // An unset run reads as the table's default (CHAR_TABLE_REF).
            let set = if el_truthy(val) { val } else { &t.default };
            if !self.category_member(set, category) {
                continue;
            }
            match out.last_mut() {
                Some(last) if last.1 + 1 == *lo => last.1 = hi,
                _ => out.push((*lo, hi)),
            }
        }
        out
    }

    /// A hash of everything [`Self::category_ranges`] reads: which category
    /// table is current, its runs and the bits of every category set in it. A
    /// compiled `\cC` regexp stays valid exactly while this is unchanged.
    pub fn category_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let table = self.current_category_table();
        if let Value::Obj(id) = table {
            id.hash(&mut hasher);
        }
        let bits_of = |v: &Value| match self.obj(v) {
            Some(Obj::BoolVector(bits)) => bits.clone(),
            _ => Vec::new(),
        };
        if let Some(Obj::CharTable(t)) = self.obj(&table) {
            bits_of(&t.default).hash(&mut hasher);
            for (start, v) in t.runs() {
                start.hash(&mut hasher);
                bits_of(&v).hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// `eq`-style identity comparison (used for `catch`/`throw` tags).
    pub fn values_eq(&self, a: &Value, b: &Value) -> bool {
        if !el_truthy(a) && !el_truthy(b) {
            return true;
        }
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => x == y,
            (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits(),
            (Value::Obj(x), Value::Obj(y)) => x == y,
            (Value::Bool(true), Value::Bool(true)) => true,
            _ => false,
        }
    }

    /// Build the `(error-symbol "message")` object a `condition-case` handler
    /// binds its variable to, from a rendered "symbol: message" error string.
    /// Detach the current lexical scope chain, returning it. Used by `eval`,
    /// whose FORM runs in the environment its LEXICAL argument names rather than
    /// in the caller's.
    pub fn take_lex(&mut self) -> Lex {
        self.lex.take()
    }

    /// Restore a scope chain taken by [`Self::take_lex`].
    pub fn restore_lex(&mut self, lex: Lex) {
        self.lex = lex;
    }

    /// The OClosure side table, flattened for the cache: `(closure-handle, type,
    /// slot-handles)`.
    ///
    /// It is NOT reconstructible from the heap image: `oclosure--fix-type` runs
    /// when the *prelude* runs (`oclosure--accessor-prototype` is a prelude
    /// `defconst`), and a cache hit skips the prelude. Without it, every prelude
    /// OClosure came back as a plain closure and `oclosure--copy` answered
    /// "not an OClosure" on the second run of any script.
    pub fn export_oclosure_meta(&self) -> Vec<(u32, u32, Vec<u32>)> {
        self.oclosure_meta
            .iter()
            .map(|(id, m)| (*id, m.ty, m.slots.clone()))
            .collect()
    }

    /// Restore the table exported by [`Self::export_oclosure_meta`]. Handles line
    /// up because the image is imported into a host whose arena is at exactly the
    /// length it had when the image was taken.
    pub fn import_oclosure_meta(&mut self, meta: Vec<(u32, u32, Vec<u32>)>) {
        for (id, ty, slots) in meta {
            self.oclosure_meta.insert(id, OClosureMeta { ty, slots });
        }
    }

    /// A sequence's elements, or Emacs's error for what it actually is.
    ///
    /// An improper list names its offending TAIL (`(reverse (cons 1 2))` is
    /// `(wrong-type-argument listp 2)`), while a non-sequence names itself.
    pub fn seq_vec_checked(&mut self, v: &Value) -> Result<Vec<Value>, String> {
        // A cons is walked with `FOR_EACH_TAIL` FIRST, because that walk is the
        // only one that terminates on a circular list. `Fmapconcat`, `Fmapcar`
        // and `Fmapc` all begin with `Flength (sequence)` for exactly this
        // reason, and this is the gate they reach it through here; without it
        // `(mapconcat #'identity CIRCULAR ",")` ran forever where Emacs signals
        // `(circular-list …)`.
        if matches!(self.obj(v), Some(Obj::Cons(..))) {
            let mut out = Vec::new();
            let mut w = crate::builtins::TailWalk::new(v);
            while let Some((car, cdr)) = w.cons(self) {
                out.push(car);
                if w.step(cdr) {
                    let tail = w.tail.clone();
                    return Err(self.signal_circular_list(&tail));
                }
            }
            if !el_nil(&w.tail) {
                // `CHECK_LIST_END`: an improper list names its TAIL here, not the
                // whole list — `(mapconcat #'identity (cons "a" 9))` is
                // `(wrong-type-argument listp 9)`.
                return Err(self.signal_wrong_type("listp", &w.tail));
            }
            return Ok(out);
        }
        if let Some(items) = self.seq_vec(v) {
            return Ok(items);
        }
        Err(self.signal_wrong_type("sequencep", v))
    }

    /// The function a designator names: a symbol resolves through its function
    /// cell (following aliases), anything else is already a function.
    ///
    /// `funcall`/`apply` resolve before calling, which is why Emacs's arity error
    /// from them names `#<subr char-to-string>` where a direct `(char-to-string)`
    /// names the symbol.
    /// Whether a function cell holds a macro: a macro closure, or a
    /// `(macro . FN)` cons.
    fn is_macro_cell(&self, cell: &Value) -> bool {
        match self.obj(cell) {
            Some(Obj::Closure { is_macro, .. }) => *is_macro,
            Some(Obj::Cons(car, _)) => self.sym_name(car).as_deref() == Some("macro"),
            _ => false,
        }
    }
    pub fn function_designator(&mut self, f: &Value) -> Value {
        let mut cur = f.clone();
        for _ in 0..16 {
            match self.obj(&cur) {
                Some(Obj::Symbol(s)) => match s.function.clone() {
                    // An autoload object cannot be called as a value: keep the
                    // symbol so `call_function' loads the file and retries.
                    Some(_) if self.indirect_autoload(&cur).is_some() => return cur,
                    // A macro cannot be funcalled, and `funcall_general` names
                    // the designator as passed in its `invalid-function` signal,
                    // so keep it rather than the `(macro . FN)` it leads to.
                    Some(next) if self.is_macro_cell(&next) => return f.clone(),
                    Some(next) => cur = next,
                    None => return cur,
                },
                _ => return cur,
            }
        }
        cur
    }

    /// Signal Emacs's `(wrong-number-of-arguments FUNCTION COUNT)`.
    ///
    /// The data holds the function *object*. Rendering it into the message and
    /// re-reading it (which is how the other error helpers build their data) cannot
    /// work here: a closure prints as `#[(x) (x) (t)]`, and no reader can turn that
    /// back into the closure it came from.
    ///
    /// FUNCTION is the object only for a C subr and an interpreted closure. A
    /// *byte-compiled* function never reaches `funcall_lambda`'s signal at all:
    /// its integral arglist sends it straight to `exec_byte_code`, which checks
    /// the arity itself and reports the packed template instead of the callee
    /// (bytecode.c:519-529 on emacs-30):
    ///
    /// ```text
    ///   bool rest      = (args_template & 128) != 0;
    ///   int  mandatory =  args_template & 127;
    ///   ptrdiff_t nonrest = args_template >> 8;
    ///   if (! (mandatory <= nargs && (rest || nargs <= nonrest)))
    ///     Fsignal (Qwrong_number_of_arguments,
    ///              list2 (Fcons (make_fixnum (mandatory), make_fixnum (nonrest)),
    ///                     make_fixnum (nargs)));
    /// ```
    ///
    /// so the datum is `(MANDATORY . NONREST)` — NONREST counts the non-`&rest`
    /// formals, which is why `error`, whose `&rest` makes `func-arity` say
    /// `(1 . many)`, still reports `(1 . 1)`. See `lisp_level_arity` for why
    /// elisprs has to know which of its subrs Emacs implements this way.
    /// `funcall_lambda` / `exec_byte_code` for a macro's expander: a user macro is
    /// an interpreted closure, named itself (the cdr of `(macro . FN)`); a prelude
    /// macro stands for byte-compiled Lisp and reports `(MANDATORY . NONREST)`,
    /// as `(macroexpand '(push 1))` does in Emacs: `(2 . 2) 1`.
    pub fn signal_macro_wrong_nargs(
        &mut self,
        macro_obj: &Value,
        params: &Params,
        argc: usize,
    ) -> String {
        let prelude = self.is_prelude_object(macro_obj);
        // A macro closure prints as `(macro . FN)`; the datum is FN.
        let fun = match self.obj(macro_obj) {
            Some(Obj::Closure {
                params,
                body,
                env,
                dynamic,
                src,
                ..
            }) => {
                let c = Obj::Closure {
                    params: params.clone(),
                    body: body.clone(),
                    is_macro: false,
                    env: env.clone(),
                    dynamic: *dynamic,
                    src: src.clone(),
                };
                if prelude {
                    macro_obj.clone()
                } else {
                    self.alloc(c)
                }
            }
            _ => macro_obj.clone(),
        };
        let subject = if prelude {
            let mandatory = params.required.len() as i64;
            let nonrest = mandatory + params.optional.len() as i64;
            self.cons(Value::Int(mandatory), Value::Int(nonrest))
        } else {
            fun
        };
        let sym = self.intern("wrong-number-of-arguments");
        let data = self.list_from(vec![subject.clone(), Value::Int(argc as i64)]);
        let msg = format!(
            "wrong-number-of-arguments: {} {argc}",
            self.print(&subject, true)
        );
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        msg
    }

    /// `(when)` / `(unless)`: the byte-compiled `(cond &rest body)` expander
    /// rejects a missing COND with its arity template, `((1 . 1) 0)`.
    pub fn signal_intrinsic_macro_wrong_nargs(&mut self) -> String {
        let sym = self.intern("wrong-number-of-arguments");
        let template = self.cons(Value::Int(1), Value::Int(1));
        let data = self.list_from(vec![template, Value::Int(0)]);
        let obj = self.cons(sym, data);
        let msg = "wrong-number-of-arguments: (1 . 1) 0".to_string();
        self.set_pending_error(&msg, obj);
        msg
    }

    /// The `wrong-number-of-arguments` of a call to a prelude or user CLOSURE.
    ///
    /// A closure the prelude defined models Emacs's preloaded or autoloaded Lisp,
    /// which ships byte-compiled: `exec_byte_code` signals the packed
    /// `(MANDATORY . NONREST)` template, not the function (NONREST counts the
    /// formals before `&rest`). The exception is a name that is a C subr in Emacs
    /// (`PRELUDE_C_SUBR_NAMES`), which names the callee as written. A closure
    /// the program defined is interpreted in Emacs too and names the closure.
    pub fn signal_closure_wrong_nargs(
        &mut self,
        callee: &Value,
        object: &Value,
        argc: usize,
    ) -> String {
        if self.is_prelude_object(object) {
            let named_subr = self
                .sym_name(callee)
                .is_some_and(|n| PRELUDE_C_SUBR_NAMES.binary_search(&n.as_str()).is_ok());
            if named_subr {
                return self.signal_wrong_nargs_subject(callee.clone(), argc);
            }
            if let Some(Obj::Closure { params, .. }) = self.obj(object) {
                let mandatory = params.required.len() as i64;
                let nonrest = mandatory + params.optional.len() as i64;
                let template = self.cons(Value::Int(mandatory), Value::Int(nonrest));
                return self.signal_wrong_nargs_subject(template, argc);
            }
        }
        self.signal_wrong_nargs(object, argc)
    }

    pub fn signal_wrong_nargs_subject(&mut self, subject: Value, argc: usize) -> String {
        let sym = self.intern("wrong-number-of-arguments");
        let data = self.list_from(vec![subject.clone(), Value::Int(argc as i64)]);
        let display = format!("{} {}", self.print(&subject, true), argc);
        let obj = self.cons(sym, data);
        let msg = format!("wrong-number-of-arguments: {display}");
        self.set_pending_error(&msg, obj);
        msg
    }

    pub fn signal_wrong_nargs(&mut self, callee: &Value, argc: usize) -> String {
        let sym = self.intern("wrong-number-of-arguments");
        let count = Value::Int(argc as i64);
        let subject = match self.byte_compiled_arity_template(callee) {
            Some((mandatory, nonrest)) => {
                self.cons(Value::Int(mandatory as i64), Value::Int(nonrest as i64))
            }
            None => callee.clone(),
        };
        let data = self.list_from(vec![subject.clone(), count]);
        let display = format!("{} {}", self.print(&subject, true), argc);
        let obj = self.cons(sym, data);
        let msg = format!("wrong-number-of-arguments: {display}");
        self.set_pending_error(&msg, obj);
        msg
    }

    /// The `(MANDATORY . NONREST)` template `exec_byte_code` would report for
    /// `callee`, or `None` when Emacs reaches this call through a path that
    /// names the callee itself (a C subr, an interpreted closure).
    ///
    /// Only a subr designator can qualify: a closure elisprs built from a
    /// `defun` is the interpreted shape in Emacs too, and `funcall_lambda`
    /// names it.
    fn byte_compiled_arity_template(&self, callee: &Value) -> Option<(u16, u16)> {
        let mut cur = callee.clone();
        for _ in 0..64 {
            match self.obj(&cur) {
                Some(Obj::Subr { name, .. }) => return lisp_level_arity(name),
                Some(Obj::Symbol(s)) => cur = s.function.clone()?,
                _ => return None,
            }
        }
        None
    }

    /// lisp.h `circular_list (list)` — `xsignal1 (Qcircular_list, list)`, the
    /// signal `FOR_EACH_TAIL` raises when the hare catches the tortoise.
    ///
    /// The datum is the tail the walk was standing on, carried as the object so
    /// `condition-case` binds the real list. The MESSAGE deliberately does not
    /// render it: this printer walks the cdr chain, and the only reason the
    /// signal exists is that the chain has no end. `length` states the same
    /// limitation from the other direction.
    pub fn signal_circular_list(&mut self, list: &Value) -> String {
        let sym = self.intern("circular-list");
        let data = self.list_from(vec![list.clone()]);
        let obj = self.cons(sym, data);
        let msg = "circular-list: circular list".to_string();
        self.set_pending_error(&msg, obj);
        msg
    }

    /// `(wrong-type-argument PRED VALUE)` with VALUE carried as the *object*.
    ///
    /// The usual path renders the value into the message and re-reads it, which
    /// only works for values that have read syntax. A marker, a buffer or a
    /// closure prints as `#<…>` / `#[…]`, which the reader rejects — so the datum
    /// was silently dropped and the condition came back as `(wrong-type-argument
    /// PRED)` with no offender at all.
    pub fn signal_wrong_type(&mut self, pred: &str, value: &Value) -> String {
        let msg = format!("wrong-type-argument: {pred} {}", self.print(value, true));
        let sym = self.intern("wrong-type-argument");
        let p = self.intern(pred);
        let data = self.list_from(vec![p, value.clone()]);
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        msg
    }

    /// Signal Emacs's `(error "MESSAGE" DATUM)` — `xsignal2 (Qerror,
    /// build_string (MESSAGE), DATUM)`, the shape `secure_hash` and `tzlookup`
    /// use.
    ///
    /// The message-only path renders DATUM into the message text and re-reads it,
    /// which for a plain `error` produces the one-element data `("MESSAGE DATUM")`
    /// — the datum fused into the message string rather than standing beside it.
    pub fn signal_error_with(&mut self, message: &str, datum: &Value) -> String {
        let msg = format!("error: {message} {}", self.print(datum, true));
        let sym = self.intern("error");
        let m = self.new_string(message);
        let data = self.list_from(vec![m, datum.clone()]);
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        msg
    }

    /// Signal Emacs's `signal_error (S, ARG)` (eval.c:2000-2007, emacs-30.2):
    ///
    /// ```text
    ///   if (NILP (Fproper_list_p (arg)))
    ///     arg = list1 (arg);
    ///   xsignal (Qerror, Fcons (build_string (s), arg));
    /// ```
    ///
    /// so the error data is `("S" . ARG)`, and ARG is SPLICED when it is already
    /// a proper list rather than nested inside one. That is not the same shape as
    /// [`Self::signal_error_with`], which ports `xsignal2` and always nests: for
    /// a symbol or a number the two agree, for a list they do not, and for nil
    /// this one produces the message alone. C code reaches for whichever it
    /// means, so both exist here.
    pub fn signal_error_arg(&mut self, message: &str, arg: &Value) -> String {
        let msg = format!("error: {message} {}", self.print(arg, true));
        let sym = self.intern("error");
        let m = self.new_string(message);
        let mut items = vec![m];
        match self.list_vec(arg) {
            Some(tail) => items.extend(tail),
            None => items.push(arg.clone()),
        }
        let data = self.list_from(items);
        let obj = self.cons(sym, data);
        self.set_pending_error(&msg, obj);
        msg
    }

    /// Record the error object that belongs to `msg` (the string the failing call
    /// returns as its `Err`). See [`Self::take_pending_error`].
    pub fn set_pending_error(&mut self, msg: &str, obj: Value) {
        self.pending_error = Some((msg.to_string(), obj));
    }

    /// The error object recorded for `msg`, if any. An object recorded for a
    /// *different* message belongs to an error that has already been dealt with —
    /// it must not stand in for this one.
    pub fn take_pending_error(&mut self, msg: &str) -> Option<Value> {
        match &self.pending_error {
            Some((m, _)) if m == msg => self.pending_error.take().map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn make_error_object(&mut self, e: &str) -> Value {
        // Conditions Emacs signals with an empty DATA list: the condition object
        // is just `(SYMBOL)` with no message datum (`arith-error`, `end-of-file`,
        // `beginning-of-buffer`, `end-of-buffer`). Their human-readable text lives
        // in the symbol's `error-message`, not in the data, so drop it here. The
        // generic `error`/`user-error` symbols keep the message as data.
        const NIL_DATA_ERRORS: &[&str] = &[
            "arith-error",
            "overflow-error",
            "end-of-file",
            "beginning-of-buffer",
            "end-of-buffer",
        ];
        let trimmed = e.trim();
        let sym_candidate = trimmed.split_once(':').map_or(trimmed, |(s, _)| s.trim());
        if NIL_DATA_ERRORS.contains(&sym_candidate) {
            let s = self.intern(sym_candidate);
            // `end-of-file` read from a string is bare too (lread.c
            // `end_of_file_error`); the readers of a buffer or a file being
            // loaded attach their source themselves.
            return self.list_from(vec![s]);
        }
        let (sym, msg) = match e.split_once(':') {
            Some((s, m)) => (s.trim().to_string(), m.trim().to_string()),
            None => ("error".to_string(), e.to_string()),
        };
        // These conditions carry a list of *values* as DATA in Emacs, not a
        // message string: `(wrong-type-argument PREDICATE VALUE)`,
        // `(args-out-of-range ARRAY START END)`, `(void-variable SYM)`,
        // `(void-function SYM)`. The Rust helpers render those values in
        // readable form, so re-read them into separate elements.
        if matches!(
            sym.as_str(),
            "wrong-type-argument"
                | "args-out-of-range"
                | "void-variable"
                | "void-function"
                | "wrong-number-of-arguments"
                | "wrong-length-argument"
                | "invalid-function"
                // `(excessive-lisp-nesting DEPTH)` — DEPTH is the integer, not "1601".
                | "excessive-lisp-nesting"
                // `(setting-constant SYM)` — the rejected symbol itself.
                | "setting-constant"
                // `(cl-assertion-failed (FORM ARGS…))` — the failed form, as a
                // form, never its printed text.
                | "cl-assertion-failed"
                // `(cyclic-variable-indirection SYM)` — the symbol, not its name.
                | "cyclic-variable-indirection"
        ) {
            if let Some(data) = self.read_all_forms(&msg) {
                let s = self.intern(&sym);
                return self.cons(s, data);
            }
        }
        let s = self.intern(&sym);
        let m = self.new_string(msg);
        self.list_from(vec![s, m])
    }

    /// Read every form in `src` into a proper list (used to reconstruct error
    /// DATA from a rendered message). None if nothing parses.
    fn read_all_forms(&mut self, src: &str) -> Option<Value> {
        let len = src.chars().count();
        let mut forms = Vec::new();
        let mut pos = 0;
        while pos < len {
            match crate::reader::read_one(self, src, pos) {
                Ok((v, next)) if next > pos => {
                    forms.push(v);
                    pos = next;
                }
                _ => break,
            }
        }
        if forms.is_empty() {
            None
        } else {
            Some(self.list_from(forms))
        }
    }
}

/// The `(PRECISION, CONVERSION)` of a `float-output-format` that print.c's
/// `float_to_string` accepts, or `None` for one it ignores. PRECISION is
/// `None` when no digits follow the `.`.
fn parse_float_output_format(spec: &str) -> Option<(Option<usize>, char)> {
    let rest = spec.strip_prefix("%.")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let conv_rest = &rest[digits.len()..];
    let mut it = conv_rest.chars();
    let conv = it.next()?;
    if !matches!(conv, 'e' | 'f' | 'g') || it.next().is_some() {
        return None;
    }
    if digits.is_empty() {
        return Some((None, conv));
    }
    // `DBL_DIG < width` loses on the first digit past 15.
    let prec: usize = digits.parse().ok().filter(|&p| p <= 15)?;
    if prec == 0 && conv != 'f' {
        return None;
    }
    Some((Some(prec), conv))
}

/// Print a finite float the way Emacs does: the shortest round-tripping form,
/// choosing exponential notation when the decimal exponent is ≤ -5, or ≥ 15 and
/// the exponential string is shorter (so `1e15` => `1e+15` but
/// `1234567890123456.0` stays decimal). Integer-valued floats keep a `.0`.
pub fn format_float(f: f64) -> String {
    // Emacs prints a float as the shortest string that reads back as the same
    // float (`float_to_string` → gnulib `dtoastr`), formatted like C's `%g`: it
    // tries precision 15, 16, then 17 and takes the first that round-trips. That
    // is why `(float most-positive-fixnum)` prints as `2.305843009213694e+18`
    // rather than `2305843009213694000.0` — %g goes exponential once the decimal
    // exponent reaches the precision.
    // gnulib's `ftoastr` starts at precision 1 for a subnormal (where a single
    // significant digit already round-trips: 5e-324) and at DBL_DIG = 15
    // otherwise (so 1e10 prints as 10000000000.0, not 1e+10).
    let start = if f != 0.0 && f.abs() < f64::MIN_POSITIVE {
        1
    } else {
        15
    };
    for prec in start..=17 {
        let s = format_g(f, prec);
        if s.parse::<f64>() == Ok(f) {
            return ensure_float_syntax(s);
        }
    }
    ensure_float_syntax(format_g(f, 17))
}

/// C's `%g` with the given precision: fixed notation while the decimal exponent
/// is in `-4..PREC`, exponential outside it, trailing zeros trimmed either way.
fn format_g(x: f64, prec: usize) -> String {
    let prec = prec.max(1);
    let e_form = format!("{:.*e}", prec - 1, x);
    let (mantissa, exp_str) = e_form.rsplit_once('e').unwrap_or((e_form.as_str(), "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    if exp < -4 || exp >= prec as i32 {
        let sign = if exp < 0 { '-' } else { '+' };
        // C pads the exponent to at least two digits: `1e-10`, `1e+300`.
        format!("{}e{}{:02}", trim_zeros(mantissa), sign, exp.abs())
    } else {
        let decimals = (prec as i32 - 1 - exp).max(0) as usize;
        trim_zeros(&format!("{x:.decimals$}"))
    }
}

/// Drop a fraction's trailing zeros (and a bare trailing point), as `%g` does.
fn trim_zeros(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let t = s.trim_end_matches('0');
    t.strip_suffix('.').unwrap_or(t).to_string()
}

/// A printed float must read back as a float: Emacs appends `.0` when neither a
/// decimal point nor an exponent is present (`100` → `100.0`).
fn ensure_float_syntax(s: String) -> String {
    if s.contains('.') || s.contains('e') || s.contains("INF") || s.contains("NaN") {
        s
    } else {
        format!("{s}.0")
    }
}

/// True when V is elisp `nil`.
///
/// `nil` has two spellings on the VM. A literal `nil` compiles to fusevm
/// `Undef`, but every op that answers a boolean — `Op::NumLt` and the rest of
/// the comparisons the compiler lowers `<`/`=`/`>` to — answers
/// `Value::Bool(false)`. Both are elisp's one `nil`, so every place that accepts
/// `nil` has to accept both spellings: `(length (= 5 42))` is `0` in Emacs, and
/// treating only `Undef` as the empty list made it `(wrong-type-argument
/// sequencep nil)` — an error naming the very value it refused to recognise.
pub fn el_nil(v: &Value) -> bool {
    matches!(v, Value::Undef | Value::Bool(false))
}

/// elisp truthiness: only `nil` is false.
pub fn el_truthy(v: &Value) -> bool {
    !el_nil(v)
}

/// Render a symbol name the way `prin1` does: with `\` escapes so it reads back
/// as the same symbol. The empty symbol prints as `##`.
fn print_symbol_readable(name: &str) -> String {
    if name.is_empty() {
        return "##".to_string();
    }
    // A name that would read as a number, or that starts with `?`, needs a
    // leading escape so it reads back as a symbol rather than a number or a
    // character literal.
    //
    // A leading `.` needs one only when the WHOLE name is dots: `.` is the
    // dotted-pair separator and `..` is reserved, but `.a` reads back as
    // itself — which matters because `let-alist` binds exactly those names, and
    // `(let-alist ALIST '.a)` printed the escaped form.
    let numeric = crate::reader::token_is_number(name);
    let all_dots = name.chars().all(|c| c == '.');
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        let needs_escape = matches!(
            c,
            '"' | '\\' | '\'' | ';' | '#' | '(' | ')' | ',' | '`' | '[' | ']'
        ) || (c as u32) <= 0x20
            || (i == 0 && (numeric || c == '?' || (c == '.' && all_dots)));
        if needs_escape {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// ── thread-local host ────────────────────────────────────────────────────────

thread_local! {
    static HOST: RefCell<ElispHost> = RefCell::new(ElispHost::new());
    static PRELUDE_LOADED: Cell<bool> = const { Cell::new(false) };
    /// On only while the prelude source is being lowered. Emacs's preloaded Lisp
    /// is byte-compiled, and the byte compiler turns a call to one of ~80
    /// primitives into an opcode that never consults the symbol's function cell;
    /// this flag is what tells the compiler it is lowering that same layer.
    static PRELUDE_COMPILING: Cell<bool> = const { Cell::new(false) };
    /// DAP debug execution: when on, the compiler emits `DBG_LINE` statement
    /// markers and `run_chunk` skips the tracing JIT so every marker fires
    /// through the interpreter. Off = zero overhead (no markers emitted at all).
    static DEBUG_MODE: Cell<bool> = const { Cell::new(false) };
    /// The host exactly as the prelude left it, kept so a later `reset_host` +
    /// `load_prelude` on this thread can restore that state by copy instead of
    /// rebuilding it. See [`restore_prelude_snapshot`].
    static PRELUDE_SNAPSHOT: RefCell<Option<ElispHost>> = const { RefCell::new(None) };
    /// Off disables the snapshot entirely, so `load_prelude` rebuilds from
    /// source. The equivalence test flips this to produce a cold reference to
    /// compare a restored host against.
    static PRELUDE_SNAPSHOT_ON: Cell<bool> = const { Cell::new(true) };
}

/// Enable/disable the post-prelude snapshot (default on). Turning it off also
/// drops any snapshot already held, so the next `load_prelude` rebuilds.
pub fn set_prelude_snapshot_enabled(on: bool) {
    PRELUDE_SNAPSHOT_ON.with(|c| c.set(on));
    if !on {
        PRELUDE_SNAPSHOT.with(|s| *s.borrow_mut() = None);
    }
}

/// Copy the post-prelude host back over the live host, skipping the rebuild.
///
/// Loading the prelude means reading, macro-expanding, lowering and running
/// ~every preloaded-Lisp form; measured at 7-8s per call in a debug build,
/// which is what made a test that evaluates five expressions cost 40s. The
/// state that work produces is just the `ElispHost` value, so it is taken once
/// per thread and restored by clone thereafter.
///
/// The copy is sound because nothing in the arena is written through a shared
/// handle: `Obj::Str` is replaced wholesale by
/// [`ElispHost::set_string_text`] (a fresh `Arc`, never `Arc::make_mut`), and
/// no `Rc`/`Arc` in `src/` is ever `get_mut`/`make_mut`'d — so two hosts may
/// share a payload allocation and neither can observe the other's writes.
///
/// Returns whether a snapshot was available.
pub fn restore_prelude_snapshot() -> bool {
    if !PRELUDE_SNAPSHOT_ON.with(|c| c.get()) {
        return false;
    }
    let Some(snap) = PRELUDE_SNAPSHOT.with(|s| s.borrow().clone()) else {
        return false;
    };
    HOST.with(|h| *h.borrow_mut() = snap);
    PRELUDE_LOADED.with(|c| c.set(true));
    true
}

/// Record the live host as the post-prelude snapshot. Called once per thread,
/// right after the prelude finishes loading on a cold path.
///
/// The copy is taken EAGERLY, on the first load, rather than being deferred
/// until a reload proves it will be read. Deferring was measured and is the
/// worse trade: a process that loads the prelude exactly once (`elisp FILE`,
/// `elisp -e`) saves ~0.020s of CPU — inside the 0.030s A/A band of the same
/// binary against itself, so not a number worth claiming — while libtest gives
/// every test its own thread, so deferring costs each of them a SECOND full
/// prelude rebuild. Across 196 tests that is ~94s of CPU to buy back a
/// difference that does not clear its own noise floor.
pub fn save_prelude_snapshot() {
    if !PRELUDE_SNAPSHOT_ON.with(|c| c.get()) {
        return;
    }
    let copy = HOST.with(|h| h.borrow().clone());
    PRELUDE_SNAPSHOT.with(|s| *s.borrow_mut() = Some(copy));
}

/// Enable/disable DAP debug execution (statement markers + JIT-off). Set by the
/// `--dap` server around the program compile+run; a single `Cell` load per
/// `run_chunk` when off.
pub fn set_debug_mode(on: bool) {
    DEBUG_MODE.with(|d| d.set(on));
}
/// Is DAP debug execution active? Read by the compiler (marker emission) and
/// `run_chunk` (JIT gating).
pub fn debug_mode() -> bool {
    DEBUG_MODE.with(|d| d.get())
}

pub fn with_host<R>(f: impl FnOnce(&mut ElispHost) -> R) -> R {
    HOST.with(|h| f(&mut h.borrow_mut()))
}
pub fn reset_host() {
    HOST.with(|h| *h.borrow_mut() = ElispHost::new());
    PRELUDE_LOADED.with(|c| c.set(false));
    PRELUDE_COMPILING.with(|c| c.set(false));
    // The pooled VMs hold chunks whose constants are arena handles into the host
    // just replaced; keeping them would resolve a stale handle in the new arena.
    clear_vm_pool();
    // Cached regexps were translated against the old host's syntax table.
    crate::builtins::clear_regexp_cache();
}
pub fn prelude_loaded() -> bool {
    PRELUDE_LOADED.with(|c| c.get())
}
pub fn set_prelude_loaded(b: bool) {
    PRELUDE_LOADED.with(|c| c.set(b));
}
pub fn prelude_compiling() -> bool {
    PRELUDE_COMPILING.with(|c| c.get())
}
pub fn set_prelude_compiling(b: bool) {
    PRELUDE_COMPILING.with(|c| c.set(b));
}

/// `(kill-emacs &optional ARG RESTART)` as batch Emacs runs it (emacs.c
/// `Fkill_emacs`): run `kill-emacs-hook` with each function's error reported on
/// stderr and skipped (`safe_run_hooks`), then exit with ARG when it is an
/// integer (the OS keeps its low 8 bits) and 0 otherwise. Nothing unwinds:
/// `unwind-protect` cleanups and `condition-case` handlers do not run. Inside
/// [`crate::embed::run_program`] the run ends instead of the process.
pub(crate) fn kill_emacs(args: &[Value]) -> Result<Value, String> {
    for f in hook_functions("kill-emacs-hook")? {
        if let Err(e) = call_function(&f, &[]) {
            let report = with_host(|h| {
                let obj = h
                    .take_pending_error(&e)
                    .unwrap_or_else(|| h.make_error_object(&e));
                let (f, obj) = (h.print(&f, true), h.print(&obj, true));
                format!("Error in kill-emacs-hook ({f}): {obj}")
            });
            eprintln!("{report}");
        }
    }
    let code = match args.first() {
        Some(Value::Int(n)) => (*n & 0xff) as i32,
        _ => 0,
    };
    if with_host(|h| h.capture.is_some()) {
        std::panic::resume_unwind(Box::new(crate::embed::ExitNow(code)));
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

/// The functions a hook variable runs (eval.c `run_hook_with_args`): none when
/// it is void or nil, the value itself when it is a single function, else the
/// list's elements (`t`, the "run the global value too" marker, is skipped).
fn hook_functions(hook: &str) -> Result<Vec<Value>, String> {
    let (boundp, symbol_value, functionp, sym) = with_host(|h| {
        (
            h.intern("boundp"),
            h.intern("symbol-value"),
            h.intern("functionp"),
            h.intern(hook),
        )
    });
    if el_nil(&call_function(&boundp, std::slice::from_ref(&sym))?) {
        return Ok(Vec::new());
    }
    let value = call_function(&symbol_value, &[sym])?;
    if el_nil(&value) {
        return Ok(Vec::new());
    }
    if el_truthy(&call_function(&functionp, std::slice::from_ref(&value))?) {
        return Ok(vec![value]);
    }
    let fns = with_host(|h| h.list_vec(&value)).unwrap_or_default();
    Ok(fns
        .into_iter()
        .filter(|f| !matches!(f, Value::Bool(true)))
        .collect())
}

/// Call a function designator with already-evaluated args. The single
/// re-entrant entry point: it never holds the host borrow across a callee, so a
/// closure body (run on a nested fusevm VM) can re-borrow the host freely.
/// `(wrong-number-of-arguments FUNCTION NARGS)` for the re-entrant intrinsics.
///
/// They are dispatched by NAME at the top of [`call_function`], above the
/// `Resolved::Subr` arity gate that every other subr is checked by, so each has
/// to raise its own. They used to do it by building a message string, which the
/// reader turned back into data with the designator collapsed to a bare symbol
/// — and, for the `ok_or` sites, with no argument count at all:
///
/// ```text
///   (funcall #'mapcar)          emacs (wrong-number-of-arguments #<subr mapcar> 0)
///                               was   (wrong-number-of-arguments mapcar 0)
///   (funcall #'macroexpand-1)   emacs (wrong-number-of-arguments (1 . 2) 0)
///                               was   (wrong-number-of-arguments macroexpand-1)
/// ```
///
/// `signal_wrong_nargs` carries the designator as an object, so it reports the
/// symbol for `(mapcar)` and the subr for `(funcall #'mapcar)` exactly as Emacs
/// does, and applies the byte-compiled arity template where one is due.
/// Whether a head with no function cell is genuinely void: the symbols
/// `call_function` answers by NAME (its `--catch--` family, `intercept-proceed`,
/// `__rust-compile`) and the `rust { }` FFI exports have no cell yet are callable.
fn is_void_function_head(h: &ElispHost, head: &Value) -> bool {
    if h.special_form_object(head).is_some() {
        return false;
    }
    match h.sym_name(head).as_deref() {
        Some(
            "--catch--" | "--unwind--" | "--condition-case--" | "intercept-proceed"
            | "__rust-compile",
        ) => false,
        Some(name) => !fusevm::ffi::is_registered(name),
        None => true,
    }
}

fn intrinsic_wrong_nargs(f: &Value, argc: usize) -> String {
    with_host(|h| h.signal_wrong_nargs(f, argc))
}

/// The file-name arguments a Rust file subr receives already expanded.
///
/// Each of these C functions (fileio.c, dired.c) starts with
/// `Fexpand_file_name (FILENAME, Qnil)`, so a relative name resolves against
/// `default-directory` and every error reports the absolute name:
/// `(copy-file "x" "y")` signals `(file-missing "Opening input file"
/// "No such file or directory" "<default-directory>x")`. `expand-file-name` is
/// prelude Lisp, which a subr cannot call from inside the host borrow, so the
/// expansion happens here, on the way in. `file-attributes` answers nil for a
/// name that cannot be expanded, so a non-string reaches it unexpanded.
const FILE_NAME_ARGS: &[(&str, &[usize])] = &[
    ("delete-file-internal", &[0]),
    ("delete-directory-internal", &[0]),
    ("make-directory-internal", &[0]),
    ("rename-file", &[0, 1]),
    ("copy-file", &[0, 1]),
    ("--directory-files--", &[0]),
    ("file-exists-p", &[0]),
    ("file-directory-p", &[0]),
    ("file-regular-p", &[0]),
    ("file-readable-p", &[0]),
    ("file-writable-p", &[0]),
    ("file-executable-p", &[0]),
    ("file-symlink-p", &[0]),
    ("file-attributes", &[0]),
    ("file-modes", &[0]),
    ("set-file-modes", &[0]),
    ("set-file-times", &[0]),
    ("file-newer-than-file-p", &[0, 1]),
    ("file-accessible-directory-p", &[0]),
    ("make-symbolic-link", &[1]),
    ("add-name-to-file", &[0, 1]),
];

/// ARGS with the [`FILE_NAME_ARGS`] positions expanded when F resolves to one
/// of those subrs; None otherwise (including when the user redefined it). A
/// non-string is left alone for the subr's own `stringp` check.
fn expand_file_name_args(f: &Value, args: &[Value]) -> Result<Option<Vec<Value>>, String> {
    // This runs on every call, so the name is compared in place (no clone),
    // and the function cell is resolved only for one of the listed names.
    let positions = with_host(|h| {
        let name = match h.obj(f) {
            Some(Obj::Symbol(s)) => s.name.as_str(),
            Some(Obj::Subr { name, .. }) => name.as_str(),
            _ => return None,
        };
        let (listed, positions) = FILE_NAME_ARGS.iter().find(|(n, _)| *n == name)?;
        match h.resolve_function(f) {
            Ok(Resolved::Subr { name, .. }) if name == *listed => Some(*positions),
            _ => None,
        }
    });
    let Some(positions) = positions else {
        return Ok(None);
    };
    let expand = with_host(|h| h.intern("expand-file-name"));
    let mut out = args.to_vec();
    for &i in positions {
        if out.get(i).is_some_and(|v| with_host(|h| h.is_string(v))) {
            out[i] = call_function(&expand, &out[i..=i])?;
        }
    }
    Ok(Some(out))
}

pub fn call_function(f: &Value, args: &[Value]) -> Result<Value, String> {
    let expanded_args;
    let args = match expand_file_name_args(f, args)? {
        Some(v) => {
            expanded_args = v;
            &expanded_args[..]
        }
        None => args,
    };
    // A special form is fbound but not callable. Emacs's `funcall` sees a subr
    // with `max_args == UNEVALLED` and signals `(invalid-function #<subr if>)`
    // before looking at the arguments at all, so `(funcall 'if 1 2)` and
    // `(apply 'quote '(1))` both land here rather than reporting the form as
    // undefined.
    if let Some(subr) = with_host(|h| h.special_form_object(f)) {
        return Err(with_host(|h| h.signal_invalid_function(&subr)));
    }
    // Higher-order primitives are intercepted here so they don't run inside a
    // host borrow (which would deadlock the nested call).
    //
    // The designator may be the *subr object* rather than the symbol — that is
    // what `(funcall (symbol-function 'mapcar) …)` passes, and what any code
    // that went through `indirect-function` first passes — so the name is read
    // from either. A subr that is not in the match below falls through to the
    // ordinary path exactly as before.
    if let Some(name) = with_host(|h| {
        h.sym_name(f).or_else(|| match h.obj(f) {
            Some(Obj::Subr { name, .. }) => Some(name.clone()),
            _ => None,
        })
    }) {
        match name.as_str() {
            "kill-emacs" => return kill_emacs(args),
            "funcall" => {
                // `(funcall)` with no function designator: Emacs signals
                // `(wrong-number-of-arguments funcall 0)`, not a panic.
                if args.is_empty() {
                    return Err(intrinsic_wrong_nargs(f, 0));
                }
                let f = with_host(|h| h.function_designator(&args[0]));
                return call_function(&f, &args[1..]);
            }
            "apply" => {
                if args.is_empty() {
                    return Err(intrinsic_wrong_nargs(f, 0));
                }
                // apply spreads its LAST argument, which must be a list; with a
                // single argument that last IS `args[0]` (so `(apply '+)` fails
                // with `(wrong-type-argument listp +)`, matching Emacs).
                let spread = args.last().unwrap();
                let tail = with_host(|h| h.list_vec(spread)).ok_or_else(|| {
                    // Fapply sizes SPREAD with `list_length`, whose
                    // CHECK_LIST_END names the loop variable: the improper
                    // TAIL of a dotted list -- (apply #'+ '(1 . 2)) =>
                    // (wrong-type-argument listp 2) -- or SPREAD itself when
                    // it is not a cons at all.
                    with_host(|h| {
                        let mut t = spread.clone();
                        while let Some(Obj::Cons(_, cdr)) = h.obj(&t) {
                            t = cdr.clone();
                        }
                        h.signal_wrong_type("listp", &t)
                    })
                })?;
                let mut a: Vec<Value> = if args.len() >= 2 {
                    args[1..args.len() - 1].to_vec()
                } else {
                    Vec::new()
                };
                a.extend(tail);
                let f = with_host(|h| h.function_designator(&args[0]));
                return call_function(&f, &a);
            }
            "mapcar" => {
                if args.len() < 2 {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                // An improper list names its tail; a non-sequence names itself.
                let seq = with_host(|h| h.seq_vec_checked(&args[1]))?;
                let f = with_host(|h| h.function_designator(&args[0]));
                let mut out = Vec::with_capacity(seq.len());
                for e in seq {
                    out.push(call_function(&f, &[e])?);
                }
                return Ok(with_host(|h| h.list_from(out)));
            }
            "assoc" => {
                // fns.c `Fassoc`. TESTFN is called back into elisp, so the walk
                // cannot live inside a subr body's host borrow — but the walk
                // itself is `FOR_EACH_TAIL` exactly as `assq`/`member` use it,
                // driven here one cons at a time.
                if args.len() < 2 || args.len() > 3 {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                let key = args[0].clone();
                let alist = args[1].clone();
                let testfn = args.get(2).cloned().unwrap_or(Value::Undef);
                // `if (eq_comparable_value (key) && NILP (testfn)) return Fassq`.
                if !el_truthy(&testfn) && with_host(|h| crate::builtins::eq_comparable(h, &key)) {
                    return with_host(|h| crate::builtins::assq(h, &[key, alist]));
                }
                let mut w = crate::builtins::TailWalk::new(&alist);
                while let Some((car, cdr)) = with_host(|h| w.cons(h)) {
                    // `if (!CONSP (car)) continue;`
                    if let Some((elt_key, _)) = with_host(|h| match h.obj(&car) {
                        Some(Obj::Cons(k, v)) => Some((k.clone(), v.clone())),
                        _ => None,
                    }) {
                        let hit = if el_truthy(&testfn) {
                            let tf = with_host(|h| h.function_designator(&testfn));
                            el_truthy(&call_function(&tf, &[elt_key, key.clone()])?)
                        } else {
                            with_host(|h| crate::builtins::equal_or_eq(h, &elt_key, &key))
                        };
                        if hit {
                            return Ok(car);
                        }
                    }
                    if w.step(cdr) {
                        return Err(with_host(|h| h.signal_circular_list(&w.tail)));
                    }
                }
                let tail = w.tail.clone();
                with_host(|h| crate::builtins::check_end(h, &tail, &alist))?;
                return Ok(Value::Undef);
            }
            "mapconcat" => {
                // fns.c `Fmapconcat`: `Flength` first (which is what signals on a
                // circular or non-sequence SEQUENCE), then `mapcar1`, then
                // `Fconcat` over the results interleaved with SEPARATOR. A nil or
                // empty SEPARATOR drops the interleave entirely rather than
                // concatenating empty strings, which is the same answer.
                if args.len() < 2 || args.len() > 3 {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                let seq = with_host(|h| h.seq_vec_checked(&args[1]))?;
                let fun = with_host(|h| h.function_designator(&args[0]));
                let mut parts: Vec<Value> = Vec::with_capacity(2 * seq.len());
                let sep = args.get(2).cloned().unwrap_or(Value::Undef);
                let sep_empty = !el_truthy(&sep)
                    || with_host(|h| h.str_text(&sep).map(|s| s.is_empty()).unwrap_or(false));
                for (i, e) in seq.into_iter().enumerate() {
                    if i > 0 && !sep_empty {
                        parts.push(sep.clone());
                    }
                    parts.push(call_function(&fun, &[e])?);
                }
                return with_host(|h| crate::builtins::concat(h, &parts));
            }
            "mapc" => {
                if args.len() < 2 {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                let seq = with_host(|h| h.seq_vec_checked(&args[1]))?;
                let f = with_host(|h| h.function_designator(&args[0]));
                for e in seq {
                    call_function(&f, &[e])?;
                }
                return Ok(args[1].clone());
            }
            "sort" => {
                // Stable sort of a list/vector. Supports the classic
                // (sort SEQ PRED), the Emacs-30 keyword form
                // (sort SEQ &key :lessp :key :reverse), and (sort SEQ) which
                // falls back to the default `value<` ordering. Re-enters elisp
                // for PRED/:key so it lives here, not as a plain subr.
                if args.is_empty() {
                    return Err(intrinsic_wrong_nargs(f, 0));
                }
                // fns.c `Fsort`: two arguments are the old `(sort SEQ PRED)` call
                // (in place, whatever PRED is); any other even count is
                // "Invalid argument list"; otherwise the rest are KEYWORD VALUE
                // pairs, and an unknown keyword is `(error "Invalid keyword
                // argument" KW)`. All of that is decided before SEQ is looked at.
                let mut pred: Option<Value> = None;
                let mut key: Option<Value> = None;
                let mut reverse = false;
                let mut in_place = false;
                if args.len() == 2 {
                    // A nil PRED takes the `value<` default.
                    if el_truthy(&args[1]) {
                        pred = Some(with_host(|h| h.function_designator(&args[1])));
                    }
                    in_place = true;
                } else if args.len() % 2 == 0 {
                    return Err("error: Invalid argument list".to_string());
                } else {
                    for pair in args[1..].chunks(2) {
                        let kw = with_host(|h| h.sym_name(&pair[0])).unwrap_or_default();
                        let val = &pair[1];
                        let truthy = el_truthy(val);
                        match kw.as_str() {
                            ":key" => key = truthy.then(|| val.clone()),
                            ":lessp" => {
                                pred = truthy.then(|| with_host(|h| h.function_designator(val)))
                            }
                            ":in-place" => in_place = truthy,
                            ":reverse" => reverse = truthy,
                            _ => {
                                let bad = pair[0].clone();
                                return Err(with_host(|h| {
                                    h.signal_error_arg("Invalid keyword argument", &bad)
                                }));
                            }
                        }
                    }
                }
                let (items, was_vec) = match with_host(|h| match h.obj(&args[0]) {
                    Some(Obj::Vector(v)) => Some((v.clone(), true)),
                    _ => h.list_vec(&args[0]).map(|l| (l, false)),
                }) {
                    Some(pair) => pair,
                    // A cons that is not a proper list: Emacs's list walk names the
                    // offending tail. Anything else is not a sortable container at
                    // all.
                    None if with_host(|h| matches!(h.obj(&args[0]), Some(Obj::Cons(..)))) => {
                        return Err(with_host(|h| h.seq_vec_checked(&args[0]))
                            .expect_err("a cons that is not a proper list must fail"))
                    }
                    None => {
                        return Err(format!(
                            "wrong-type-argument: list-or-vector-p {}",
                            with_host(|h| h.print(&args[0], true))
                        ))
                    }
                };
                let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(items.len());
                for it in &items {
                    let k = match &key {
                        Some(kf) => call_function(kf, std::slice::from_ref(it))?,
                        None => it.clone(),
                    };
                    pairs.push((k, it.clone()));
                }
                // `:reverse` sorts the reversed input and reverses the result, so
                // elements that compare equal keep their original order.
                if reverse {
                    pairs.reverse();
                }
                merge_sort_by(&mut pairs, pred.as_ref())?;
                let mut sorted: Vec<Value> = pairs.into_iter().map(|(_, it)| it).collect();
                if reverse {
                    sorted.reverse();
                }
                // In-place forms write the sorted values back into the original
                // sequence and return it; otherwise build a fresh one.
                return Ok(with_host(|h| {
                    if !in_place {
                        return if was_vec {
                            h.alloc(Obj::Vector(sorted))
                        } else {
                            h.list_from(sorted)
                        };
                    }
                    if was_vec {
                        if let Value::Obj(id) = &args[0] {
                            if let Some(Obj::Vector(v)) = h.arena.get_mut(*id as usize) {
                                *v = sorted;
                                return args[0].clone();
                            }
                        }
                        h.alloc(Obj::Vector(sorted))
                    } else {
                        let mut cur = args[0].clone();
                        for val in sorted {
                            let next = match h.obj(&cur) {
                                Some(Obj::Cons(_, cdr)) => cdr.clone(),
                                _ => break,
                            };
                            if let Value::Obj(id) = cur {
                                if let Some(Obj::Cons(car, _)) = h.arena.get_mut(id as usize) {
                                    *car = val;
                                }
                            }
                            cur = next;
                        }
                        args[0].clone()
                    }
                }));
            }
            // dispnew.c `Fsleep_for` waits in `wait_reading_process_output`, which
            // runs the timers that come due meanwhile. They are Lisp, so with any
            // on `timer-list` the wait is too.
            "sleep-for" if !args.is_empty() => {
                let wait = with_host(|h| {
                    let timers = h.intern("timer-list");
                    let pending =
                        matches!(h.raw_global_value(&timers), Ok(l) if !matches!(l, Value::Undef));
                    pending.then(|| h.intern("--sleep-running-timers--"))
                });
                if let Some(wait) = wait {
                    return call_function(&wait, args);
                }
            }
            "maphash" => {
                if args.len() < 2 {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                let entries = with_host(|h| match h.obj(&args[1]) {
                    Some(Obj::HashTable(t)) => Some(t.pairs().cloned().collect::<Vec<_>>()),
                    _ => None,
                })
                .ok_or("maphash: not a hash table")?;
                for (k, v) in entries {
                    call_function(&args[0], &[k, v])?;
                }
                return Ok(Value::Undef);
            }
            // A hash table whose test came from `define-hash-table-test` has
            // elisp for its test and hash functions, so a lookup on one has to
            // call elisp — which cannot happen inside the host borrow a subr
            // body runs in. The built-in tests take the ordinary path in one
            // borrow; only a user test re-enters.
            "gethash" | "puthash" | "remhash" => {
                let table_at = if name == "puthash" { 2 } else { 1 };
                let Some(table) = args.get(table_at) else {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                };
                if let Some(t) = crate::builtins::ht_user_test(table) {
                    return match name.as_str() {
                        "gethash" => crate::builtins::gethash_user(args, &t),
                        "puthash" => crate::builtins::puthash_user(args, &t),
                        _ => crate::builtins::remhash_user(args, &t),
                    };
                }
                return with_host(|h| match name.as_str() {
                    "gethash" => crate::builtins::gethash(h, args),
                    "puthash" => crate::builtins::puthash(h, args),
                    _ => crate::builtins::remhash(h, args),
                })
                .map(|v| with_host(|h| h.promote_string(v)));
            }
            // `make-hash-table` resolves a `define-hash-table-test` name by
            // reading the symbol's `hash-table-test` property, which is an
            // elisp plist — so the lookup happens here, outside the borrow, and
            // the resolved functions are handed to the table's constructor.
            "make-hash-table" => {
                // The argument-list checks run before any test lookup, in
                // `Fmake_hash_table's order (odd count, invalid keyword, then
                // the TEST value: it must be a symbol).
                let named = with_host(|h| -> Result<Option<(Value, String)>, String> {
                    let kw = crate::builtins::hash_table_keywords(h, args)?;
                    let Some(t) = kw.test else { return Ok(None) };
                    match h.sym_name(&t) {
                        Some(n) if !matches!(n.as_str(), "eq" | "eql" | "equal" | "nil") => {
                            Ok(Some((t, n)))
                        }
                        Some(_) => Ok(None),
                        None => Err(h.signal_wrong_type("symbolp", &t)),
                    }
                })?;
                let user = match named {
                    None => None,
                    Some((sym, _)) => {
                        let getf = with_host(|h| h.intern("get"));
                        let prop = with_host(|h| h.intern("hash-table-test"));
                        let spec = call_function(&getf, &[sym.clone(), prop])?;
                        match with_host(|h| h.list_vec(&spec)) {
                            Some(fns) if fns.len() >= 2 => {
                                Some((sym, fns[0].clone(), fns[1].clone()))
                            }
                            // Never declared: make_hash_table_with signals
                            // (error "Invalid hash table test" NAME) once the
                            // argument list itself has been validated.
                            _ => None,
                        }
                    }
                };
                return with_host(|h| crate::builtins::make_hash_table_with(h, args, user));
            }
            // A function PRINTCHARFUN is called once per output character
            // (print.c `printchar`), which re-enters elisp, so that path runs
            // here; stdout, buffer and marker destinations fall through to
            // the subr. An arity the subr rejects also falls through.
            "princ" | "prin1" | "print" | "terpri" | "write-char" => {
                let (min, pcf) = if name == "terpri" { (0, 0) } else { (1, 1) };
                let ensure = name == "terpri" && args.get(1).is_some_and(el_truthy);
                if (min..=2).contains(&args.len()) && !ensure {
                    let dest = with_host(|h| crate::builtins::print_dest(h, args.get(pcf)))?;
                    if let crate::builtins::PrintDest::Function(pf) = dest {
                        if let Some(text) =
                            with_host(|h| crate::builtins::print_text(h, &name, args))?
                        {
                            let pf = with_host(|h| h.function_designator(&pf));
                            for c in text.chars() {
                                call_function(&pf, &[Value::Int(i64::from(chars::code(c)))])?;
                            }
                            return Ok(if name == "terpri" {
                                Value::Bool(true)
                            } else {
                                args[0].clone()
                            });
                        }
                    }
                }
            }
            "mapatoms" => {
                if args.is_empty() {
                    return Err(intrinsic_wrong_nargs(f, args.len()));
                }
                // The obarray defaults to the global one (the `obarray` variable).
                let ob = match args.get(1) {
                    Some(v) if !matches!(v, Value::Undef | Value::Bool(false)) => v.clone(),
                    _ => with_host(|h| {
                        let sym = h.find_symbol("obarray").unwrap_or(Value::Undef);
                        h.get_value(&sym).unwrap_or(Value::Undef)
                    }),
                };
                let syms = with_host(|h| h.obarray_symbols(&ob));
                for s in syms {
                    call_function(&args[0], &[s])?;
                }
                return Ok(Value::Undef);
            }
            // `load` reads a file's forms and evaluates them in the live host —
            // re-entrant (nested VM per form) and it dynamically rebinds
            // `load-file-name` &c, so it lives here, outside any host borrow.
            "load" => return intrinsic_load(f, args),
            // `eval` macroexpands, compiles, and runs a form — re-entrant, so it
            // lives here (outside any host borrow), like the other intrinsics.
            "eval" => {
                let form = args
                    .first()
                    .ok_or_else(|| intrinsic_wrong_nargs(f, args.len()))?;
                // `t` is a self-evaluating constant symbol (Emacs `eval_sub`:
                // its value slot holds itself).  It is represented as
                // `Value::Bool(true)`, which `compile_top` would lower to the
                // integer 1, so short-circuit it here to return `t` itself.
                if matches!(form, Value::Bool(true)) {
                    return Ok(form.clone());
                }
                // FORM is evaluated in the lexical environment given by LEXICAL —
                // NOT in the caller's. `(let ((x 5)) (eval 'x t))` signals
                // `void-variable x` in Emacs: `t` means "lexical binding, empty
                // environment". Running the chunk in the live scope chain instead
                // leaked every binding the caller happened to hold, and any closure
                // FORM created captured (and printed) them.
                //
                // A nil (or omitted) LEXICAL selects *dynamic* binding for FORM:
                // `let` binds value cells, and a `lambda` captures nothing, so
                // `(eval '(funcall (let ((x 1)) (lambda () x))) nil)` is
                // `void-variable x` — the binding is gone by the time it is called.
                let lexical = args.get(1).is_some_and(el_truthy);
                let saved = with_host(|h| h.take_lex());
                let prev_mode = with_host(|h| std::mem::replace(&mut h.dynamic_binding, !lexical));
                let out = eval_in_place(form);
                with_host(|h| {
                    h.restore_lex(saved);
                    h.dynamic_binding = prev_mode;
                });
                return out;
            }
            // The macro-expansion functions run macro expanders (re-entrant).
            "macroexpand-1" | "--macroexpand-1--" => {
                let form = args
                    .first()
                    .ok_or_else(|| intrinsic_wrong_nargs(f, args.len()))?;
                let env = args.get(1).cloned().unwrap_or(Value::Undef);
                if name == "macroexpand-1" && has_symbol_macros(&env) {
                    return symbol_macroexpand_1(form, &env);
                }
                match env_expand(form, &env)? {
                    EnvHit::Expanded(e) => return Ok(e),
                    EnvHit::Shadowed => return Ok(form.clone()),
                    EnvHit::Miss => {}
                }
                // A user macro (if any) wins; otherwise fall back to the intrinsic
                // `when`/`unless` expansions the compiler lowers as special forms.
                if let Some(e) = macroexpand_1(form)? {
                    return Ok(e);
                }
                return Ok(expand_intrinsic_macro(form)?.unwrap_or_else(|| form.clone()));
            }
            "macroexpand" => {
                // Expand the head to a fixpoint; don't recurse into sub-forms.
                let mut f = args
                    .first()
                    .ok_or_else(|| intrinsic_wrong_nargs(f, args.len()))?
                    .clone();
                let env = args.get(1).cloned().unwrap_or(Value::Undef);
                if has_symbol_macros(&env) {
                    loop {
                        let next = symbol_macroexpand_1(&f, &env)?;
                        if with_host(|h| h.values_eq(&next, &f)) {
                            return Ok(f);
                        }
                        f = next;
                    }
                }
                loop {
                    match env_expand(&f, &env)? {
                        EnvHit::Expanded(e) => {
                            // eval.c `Fmacroexpand': an expander that answers its
                            // own form ends the loop.
                            let same = with_host(|h| h.values_eq(&e, &f));
                            f = e;
                            if same {
                                break;
                            }
                            continue;
                        }
                        EnvHit::Shadowed => break,
                        EnvHit::Miss => {}
                    }
                    if let Some(e) = macroexpand_1(&f)? {
                        f = e;
                        continue;
                    }
                    if let Some(e) = expand_intrinsic_macro(&f)? {
                        f = e;
                        continue;
                    }
                    break;
                }
                return Ok(f);
            }
            "macroexpand-all" => {
                return macroexpand_all_builtin(
                    args.first()
                        .ok_or_else(|| intrinsic_wrong_nargs(f, args.len()))?,
                    args.get(1).unwrap_or(&Value::Undef),
                )
            }
            // (`replace-regexp-in-string` needs no interception: it is a Lisp
            // function here as in Emacs — the prelude port funcalls a function
            // REP itself.)
            // Nonlocal-exit intrinsics (the compiler rewrites catch/unwind-protect/
            // condition-case into these, passing lambda thunks).
            "--catch--" => return intrinsic_catch(args),
            "--unwind--" => return intrinsic_unwind(args),
            "--condition-case--" => return intrinsic_condition_case(args),
            "handler-bind-1" => return intrinsic_handler_bind(f, args),
            // callint.c `Ffuncall_interactively`: `funcall`, except that the frame
            // it makes answers `called-interactively-p`.
            "funcall-interactively" => {
                let (function, rest) = args
                    .split_first()
                    .ok_or_else(|| intrinsic_wrong_nargs(f, 0))?;
                let depth = with_host(|h| {
                    h.interactive_depths.push(h.eval_depth + 1);
                    h.interactive_depths.len()
                });
                let result = call_function(function, rest);
                with_host(|h| h.interactive_depths.truncate(depth - 1));
                return result;
            }
            // AOP pattern-intercept proceed protocol (elisprs extension). Runs the
            // original command from inside an `around` advice — re-entrant, so it
            // lives here (outside any host borrow), like the other intrinsics.
            "intercept-proceed" => return crate::intercepts::intrinsic_intercept_proceed(),
            // Inline Rust FFI: the `rust { ... }` desugar (src/rust_ffi.rs) emits
            // `(__rust-compile B64 LINE)`; compile the block to a cached cdylib
            // and register its `pub extern "C"` exports (which become callable by
            // bareword). Shells out to rustc, so it must run outside any host
            // borrow — hence here with the other intrinsics. Returns nil.
            "__rust-compile" => {
                let b64 = with_host(|h| {
                    args.first()
                        .and_then(|v| h.str_text(v).map(str::to_string))
                        .unwrap_or_default()
                });
                return fusevm::ffi::compile_and_register(&b64).map(|_| Value::Undef);
            }
            _ => {}
        }
    }

    // ── zshrs-original AOP pattern-intercept layer (elisprs extension) ──
    // Distinct from elisp nadvice (`advice-add`, per-symbol): this fires on a
    // GLOB/pattern match across many symbol names at once (`"forward-*"`, `"_*"`,
    // `"all"`) with before/after/around advice + a timing/proceed protocol. Only a
    // named (symbol) callee participates — an anonymous closure has no name to
    // match. The zero-intercept common case is a single cheap bool load; the
    // `intercept_active` guard makes advice bodies (and the proceeded original)
    // dispatch normally without re-triggering (recursion guard). See
    // [`crate::intercepts`].
    if with_host(|h| !h.intercepts.is_empty() && !h.intercept_active) {
        if let Some(name) = with_host(|h| h.sym_name(f)) {
            if let Some(result) = crate::intercepts::run_intercepts(f, &name, args)? {
                return Ok(result);
            }
        }
    }

    // The callee as written by the caller — a symbol, or the function object when
    // applied. It goes into the `wrong-number-of-arguments` data, so keep it
    // before the match binds `f` to the resolved fn pointer.
    let callee = f.clone();
    let resolved = match with_host(|h| h.resolve_function(f)) {
        Ok(r) => r,
        Err(e) => {
            // eval.c `funcall_general`: a list whose car is `lambda` is called by
            // `funcall_lambda` with an empty lexical environment, i.e. under
            // dynamic binding — `(funcall '(lambda (x) x) 4)` is 4.
            if let Some(fun) = with_host(|h| h.indirect_lambda_list(f)) {
                return call_lambda_list(&fun, args);
            }
            // A symbol whose function cell is an `autoload` object: load its
            // file (`autoload-do-load` signals if the file does not define the
            // function) and call again, as `funcall_general` does.
            if matches!(f, Value::Obj(_)) {
                if let Some(fundef) = with_host(|h| h.indirect_autoload(f)) {
                    let loader = with_host(|h| h.intern("autoload-do-load"));
                    call_function(&loader, &[fundef, f.clone()])?;
                    return call_function(f, args);
                }
            }
            // Inline Rust FFI fallback: a `rust { ... }` exported function is
            // callable by bareword when no elisp function shadows it. A user
            // `defun` still wins — it resolves above; only a `void-function` miss
            // (no function cell) reaches here, and the cheap membership check
            // keeps this off the hot path. elisp Values ARE fusevm Values, so the
            // args (ints/floats/strings) marshal straight through `try_call`.
            if let Some(r) = try_rust_ffi(f, args) {
                return r;
            }
            // eval.c `funcall_general`: a cell that is not callable is
            // `(invalid-function ORIGINAL-FUN)`, naming the designator as the
            // caller passed it. A compiler intrinsic (`when`, `defun`, `lambda`)
            // has no real function cell here, only its `(macro . FN)` stand-in,
            // and Emacs refuses that macro the same way.
            let intrinsic_macro = with_host(|h| {
                h.function_cell(f).is_none() && h.introspect_function_cell(f).is_some()
            });
            if intrinsic_macro || e.starts_with("invalid-function: ") {
                return Err(with_host(|h| h.signal_invalid_function(&callee)));
            }
            return Err(e);
        }
    };
    match resolved {
        Resolved::Subr { f, min, max, name } => {
            if args.len() < min || max.is_some_and(|m| args.len() > m) {
                let _ = &name;
                // Emacs's error data is (FUNC N): the callee as the caller wrote
                // it (a symbol, or the subr object when applied) and the argument
                // count it was given.
                return Err(with_host(|h| h.signal_wrong_nargs(&callee, args.len())));
            }
            // An alias of an intercepted primitive — `(defalias 'my-map
            // 'mapcar)`, or cl-lib's `(defalias 'cl-multiple-value-call
            // #'apply)` — resolves here to that primitive's placeholder body,
            // because the intercept above matched on the ALIAS's name. Arity
            // was checked against the alias, which is what eval_sub names;
            // dispatch the call itself through the primitive's own name.
            if std::ptr::fn_addr_eq(f, crate::builtins::intercepted_subr as SubrFn) {
                let target = with_host(|h| h.intern(&name));
                return call_function(&target, args);
            }
            // The change hooks, field constraints and property inheritance the
            // C runs Lisp for, outside the host borrow (see `crate::modhooks`).
            if let Some(r) = crate::modhooks::around(&name, f, args) {
                return r.map(|v| with_host(|h| h.promote_string(v)));
            }
            // Promote a string a subr built as a bare `Value::Str` transient
            // into a string CELL before it can be stored anywhere: an elisp
            // value that reaches a variable, a cons, or a hash table has to be
            // the mutable object, or `aset` on it would signal `arrayp`.
            with_host(|h| f(h, args).map(|v| h.promote_string(v)))
        }
        Resolved::Closure {
            params,
            body,
            is_macro,
            env,
            dynamic,
            object,
        } => {
            // eval.c `funcall_general`: a `(macro . FN)` cell is not callable,
            // and the signal names the designator the caller passed.
            if is_macro {
                return Err(with_host(|h| h.signal_invalid_function(&callee)));
            }
            // `funcall_lambda`'s signal names the resolved closure, not the
            // designator: `xsignal2 (Qwrong_number_of_arguments, … fun, …)`.
            // Passing `callee` here made `(f1 1 2)` report `f1` where Emacs
            // reports `#[(a) (a) (t)]`, and `defalias`ing a second name onto the
            // same function reported that second name.
            let max = params.required.len() + params.optional.len();
            if args.len() < params.required.len() || (params.rest.is_none() && args.len() > max) {
                return Err(with_host(|h| {
                    h.signal_closure_wrong_nargs(&callee, &object, args.len())
                }));
            }
            // The one place a user function body is entered: every compiled
            // `CALL`, `funcall` and `apply` funnels through here, so the DAP
            // function-breakpoint check is hooked once rather than per caller.
            crate::dap::enter_function(&callee);
            with_host(|h| h.watch_captured_env(&object, &env));
            run_closure(&params, &body, env, dynamic, args)
        }
    }
}

/// eval.c `funcall_lambda` for a `(lambda ARGLIST . BODY)` list: `eval` of
/// `(function FUN)` under dynamic binding builds the closure Emacs interprets
/// the list as. The list itself is what an arity error names, and a list whose
/// cdr is not a cons is `invalid-function`.
fn call_lambda_list(fun: &Value, args: &[Value]) -> Result<Value, String> {
    let (eval_sym, form, well_formed) = with_host(|h| {
        let well_formed = matches!(h.obj(fun), Some(Obj::Cons(_, rest)) if matches!(h.obj(rest), Some(Obj::Cons(..))));
        let fsym = h.intern("function");
        (
            h.intern("eval"),
            h.list_from(vec![fsym, fun.clone()]),
            well_formed,
        )
    });
    if !well_formed {
        return Err(with_host(|h| h.signal_invalid_function(fun)));
    }
    let closure = call_function(&eval_sym, &[form, Value::Undef])?;
    if let Ok(Resolved::Closure { params, .. }) = with_host(|h| h.resolve_function(&closure)) {
        let max = params.required.len() + params.optional.len();
        if args.len() < params.required.len() || (params.rest.is_none() && args.len() > max) {
            return Err(with_host(|h| h.signal_wrong_nargs(fun, args.len())));
        }
    }
    call_function(&closure, args)
}

/// The inline-Rust FFI fallback, kept OUT of [`call_function`]'s frame.
///
/// `call_function` is on the elisp recursion path — every nested elisp call
/// stacks one of its frames — and it is a large function already. Its locals are
/// stack slots whether or not the branch holding them runs, so an argument
/// vector declared inline here would widen every frame of a deep recursion for a
/// path that fires only on a `void-function` miss. `#[inline(never)]` keeps it a
/// call away.
#[inline(never)]
fn try_rust_ffi(f: &Value, args: &[Value]) -> Option<Result<Value, String>> {
    let name = with_host(|h| h.sym_name(f))?;
    if !fusevm::ffi::is_registered(&name) {
        return None;
    }
    // A string argument travels as an arena HANDLE, which means nothing to a
    // `pub extern "C" fn(*const c_char)`. Hand the marshaller a view of the text
    // instead; the callee copies it either way, so flattening loses no identity.
    let flat: Vec<Value> = with_host(|h| args.iter().map(|v| h.str_view(v)).collect());
    let r = fusevm::ffi::try_call(&name, &flat)?;
    Some(r.map(|v| with_host(|h| h.promote_string(v))))
}

/// Stable merge sort driven by an elisp less-than predicate. `pred` is called as
/// `(pred a b)`; a non-nil result means `a` precedes `b`. Equal elements keep
/// their input order (the merge takes from the left run on ties).
fn num_f(v: &Value) -> Option<f64> {
    match v {
        Value::Int(n) => Some(*n as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

/// Default `value<` ordering used by `(sort SEQ)` with no predicate: numbers
/// compare numerically, strings and symbol names lexically.
fn value_lt(a: &Value, b: &Value) -> Result<bool, String> {
    if let (Some(x), Some(y)) = (num_f(a), num_f(b)) {
        return Ok(x < y);
    }
    if let (Some(x), Some(y)) = with_host(|h| {
        (
            h.str_text(a).map(str::to_string),
            h.str_text(b).map(str::to_string),
        )
    }) {
        return Ok(x < y);
    }
    match (with_host(|h| h.sym_name(a)), with_host(|h| h.sym_name(b))) {
        (Some(x), Some(y)) => Ok(x < y),
        // Everything else — lists, vectors, and every cross-type pair — is the
        // prelude's `value<`, which already carries Emacs 30's class rules and
        // its `(type-mismatch A B)` signal. Duplicating them here would be a
        // second implementation of the same order, and it was the reason a
        // default-predicate `sort` reported "value<: unsupported comparison"
        // where Emacs signals `(type-mismatch "010" t)`.
        _ => {
            let f = with_host(|h| h.intern("value<"));
            Ok(el_truthy(&call_function(&f, &[a.clone(), b.clone()])?))
        }
    }
}

/// Stable merge sort of `(key, item)` pairs by `key`. With `pred` it re-enters
/// elisp `(pred key_j key_i)`; without, it falls back to `value_lt`.
fn merge_sort_by(items: &mut Vec<(Value, Value)>, pred: Option<&Value>) -> Result<(), String> {
    let n = items.len();
    if n < 2 {
        return Ok(());
    }
    let lt = |x: &Value, y: &Value| -> Result<bool, String> {
        match pred {
            Some(p) => {
                let r = call_function(p, &[x.clone(), y.clone()])?;
                Ok(!matches!(r, Value::Undef | Value::Bool(false)))
            }
            None => value_lt(x, y),
        }
    };
    // Emacs 30 sorts with `tim_sort` (src/sort.c, the CPython listsort port),
    // and its COMPARISON ORDER is observable through a side-effecting or
    // throwing predicate: `count_run` first calls pred(a[1], a[0]) — so
    // (sort '(t 1.0 nil) #'string-to-number) dies on 1.0, not nil. For inputs
    // shorter than MAX_MINRUN (64) — every list differential fuzzing produces —
    // tim_sort is exactly count_run + binary insertion, reproduced verbatim
    // here. Longer inputs keep the stable merge sort below (same result;
    // Emacs's merge machinery would call the predicate in a different order).
    if n < 64 {
        // count_run: pred(a[1], a[0]) picks ascending (extend while NOT less)
        // vs strictly-descending (extend while less, then reverse — strictness
        // is what keeps the reversal stable).
        let mut run = 2;
        if lt(&items[1].0, &items[0].0)? {
            while run < n && lt(&items[run].0, &items[run - 1].0)? {
                run += 1;
            }
            items[..run].reverse();
        } else {
            while run < n && !lt(&items[run].0, &items[run - 1].0)? {
                run += 1;
            }
        }
        // binarysort: insert a[start] into the sorted prefix a[0..start],
        // probing pred(pivot, a[mid]) and landing AFTER equals (stable).
        for start in run..n {
            let (mut l, mut r) = (0usize, start);
            while l < r {
                let p = l + ((r - l) >> 1);
                if lt(&items[start].0, &items[p].0)? {
                    r = p;
                } else {
                    l = p + 1;
                }
            }
            items[l..=start].rotate_right(1);
        }
        return Ok(());
    }
    let mid = n / 2;
    let mut right = items.split_off(mid);
    merge_sort_by(items, pred)?;
    merge_sort_by(&mut right, pred)?;
    let left = std::mem::take(items);
    let (mut i, mut j) = (0, 0);
    items.reserve(left.len() + right.len());
    while i < left.len() && j < right.len() {
        // Take from the right only when right[j] strictly precedes left[i].
        let rhs_first = match pred {
            Some(p) => {
                let r = call_function(p, &[right[j].0.clone(), left[i].0.clone()])?;
                !matches!(r, Value::Undef | Value::Bool(false))
            }
            None => value_lt(&right[j].0, &left[i].0)?,
        };
        if rhs_first {
            items.push(right[j].clone());
            j += 1;
        } else {
            items.push(left[i].clone());
            i += 1;
        }
    }
    items.extend_from_slice(&left[i..]);
    items.extend_from_slice(&right[j..]);
    Ok(())
}

/// Open a lexical scope (child of the closure's captured `env`), bind `args` to
/// the params, run the body on a nested fusevm VM, then close the scope. Used by
/// both function application and macro expansion (where `args` are the
/// unevaluated argument forms). Holds no host borrow across the nested run.
/// Call a closure: open a scope over its captured environment, bind the
/// parameters, run the body, then unwind.
///
/// `dynamic` is the closure's binding mode ([`Obj::Closure::dynamic`]). It is
/// installed for the duration of the call, so a function made under
/// `lexical-binding` nil binds its parameters — and every `let` its body runs —
/// on the specstack, and any `lambda` that body creates is dynamic in turn. The
/// previous mode is restored on every exit path, including a signalled error.
fn run_closure(
    params: &Rc<Params>,
    body: &Rc<Chunk>,
    env: Lex,
    dynamic: bool,
    args: &[Value],
) -> Result<Value, String> {
    // One nested elisp call is several Rust frames deep — `run_closure`, the
    // nested `VM::run`, its dispatch loop, `ext_dispatch`, `call_function` —
    // and elisp recursion is bounded by `max-lisp-eval-depth` (default 1600),
    // not by the OS stack. On a thread with the platform default stack that
    // limit is unreachable: the process aborts on a hardware stack overflow
    // first, which is not a signal any `condition-case` can catch. The reader
    // already grows the stack on demand for exactly this reason
    // (`reader.rs`'s `read_form`); doing it here makes
    // `excessive-lisp-nesting` the thing that fires, on any thread, rather
    // than the stack guard page.
    //
    // `maybe_grow` is a stack-pointer comparison when there is headroom, so
    // the ordinary call pays a compare and a branch.
    stacker::maybe_grow(256 * 1024, 8 * 1024 * 1024, || {
        run_closure_inner(params, body, env, dynamic, args)
    })
}

fn run_closure_inner(
    params: &Rc<Params>,
    body: &Rc<Chunk>,
    env: Lex,
    dynamic: bool,
    args: &[Value],
) -> Result<Value, String> {
    with_host(|h| h.enter_eval_frame())?;
    let entry = with_host(|h| h.scope_depth());
    let prev_mode = with_host(|h| std::mem::replace(&mut h.dynamic_binding, dynamic));
    let setup = with_host(|h| {
        h.open_scope_in(env.clone());
        h.bind_params_into_scope(params, args)
    });
    if let Err(e) = setup {
        with_host(|h| {
            h.unwind_scopes_to(entry);
            h.dynamic_binding = prev_mode;
            h.leave_eval_frame();
        });
        return Err(e);
    }
    let result = run_body(body);
    // Unwind to the entry depth (not just one scope): a `throw`/error out of an
    // inner `let` inside the body leaks scopes that this restores.
    with_host(|h| {
        h.unwind_scopes_to(entry);
        h.dynamic_binding = prev_mode;
        h.leave_eval_frame();
    });
    result
}

/// What a macro ENVIRONMENT says about a form's head (macroexp.el
/// `macroexpand-1`): `(assq HEAD ENVIRONMENT)` found nothing, found an entry
/// whose cdr is nil (the name is shadowed as a non-macro, so expansion stops
/// there), or found an expander, which has been applied to the form's
/// arguments.
pub(crate) enum EnvHit {
    Miss,
    Shadowed,
    Expanded(Value),
}

/// Consult ENV for FORM's head, applying the expander when there is one.
pub(crate) fn env_expand(form: &Value, env: &Value) -> Result<EnvHit, String> {
    let entry = with_host(|h| {
        let Some(Obj::Cons(head, rest)) = h.obj(form) else {
            return None;
        };
        let (head, rest) = (head.clone(), rest.clone());
        let mut e = env.clone();
        while let Some(Obj::Cons(item, next)) = h.obj(&e) {
            if let Some(Obj::Cons(k, v)) = h.obj(item) {
                if h.values_eq(k, &head) {
                    return Some((v.clone(), rest));
                }
            }
            e = next.clone();
        }
        None
    });
    match entry {
        None => Ok(EnvHit::Miss),
        Some((expander, _)) if !el_truthy(&expander) => Ok(EnvHit::Shadowed),
        Some((expander, rest)) => {
            let args = with_host(|h| h.list_vec(&rest)).unwrap_or_default();
            let f = with_host(|h| h.function_designator(&expander));
            Ok(EnvHit::Expanded(call_function(&f, &args)?))
        }
    }
}

/// macroexp.el's rewrite of `(funcall #'NAME ARGS...)` to `(NAME ARGS...)`, which
/// lets the compiler macro of NAME see the call. A special form or a macro is
/// left for `funcall` to refuse (bug#46636).
fn direct_call(form: &Value) -> Option<Value> {
    with_host(|h| {
        if h.car_name(form)? != "funcall" {
            return None;
        }
        let Some(Obj::Cons(_, rest)) = h.obj(form) else {
            return None;
        };
        let Some(Obj::Cons(function, args)) = h.obj(rest) else {
            return None;
        };
        let (function, args) = (function.clone(), args.clone());
        if h.car_name(&function)? != "function" {
            return None;
        }
        let name = h.list_vec(&function)?.get(1)?.clone();
        let special = crate::builtins::is_special_form(&h.sym_name(&name)?);
        let is_macro = crate::builtins::macrop(h, std::slice::from_ref(&name));
        let is_macro = is_macro.is_ok_and(|v| !matches!(v, Value::Undef));
        (!special && !is_macro).then(|| h.cons(name, args))
    })
}

/// FORM with its head replaced by the special form it is an alias of, as
/// `eval_sub` finds it through `indirect_function`: after
/// `(defalias 'cl-locally #'progn)`, `(cl-locally 1 2)` is `(progn 1 2)`.
fn resolve_special_form_alias(form: &Value) -> Option<Value> {
    with_host(|h| {
        let Some(Obj::Cons(head, rest)) = h.obj(form) else {
            return None;
        };
        let (mut target, rest) = (h.function_alias(head)?, rest.clone());
        // `defalias` refuses a cycle, so the chain ends.
        while let Some(next) = h.function_alias(&target) {
            target = next;
        }
        let special = h
            .sym_name(&target)
            .is_some_and(|n| crate::builtins::is_special_form(&n));
        special.then(|| h.cons(target, rest))
    })
}

/// Whether ENV carries the symbol macros of an enclosing `cl-symbol-macrolet`.
fn has_symbol_macros(env: &Value) -> bool {
    with_host(|h| {
        h.list_vec(env).is_some_and(|entries| {
            entries
                .iter()
                .any(|e| h.car_name(e).as_deref() == Some(":cl-symbol-macros"))
        })
    })
}

/// cl-macs.el advises `macroexpand-1` with `cl--sm-macroexpand-1` while it
/// expands the body of a `cl-symbol-macrolet`. The expanders here do not go
/// through the function cell the advice lands on, so they call it directly
/// whenever the environment has symbol macros.
fn symbol_macroexpand_1(form: &Value, env: &Value) -> Result<Value, String> {
    let (expander, plain) = with_host(|h| {
        (
            h.intern("cl--sm-macroexpand-1"),
            h.intern("--macroexpand-1--"),
        )
    });
    call_function(&expander, &[plain, form.clone(), env.clone()])
}

/// One step of macro expansion: if `form` is `(macro-name . arg-forms)`, run the
/// macro on the *unevaluated* arg forms and return the expansion. Else `None`.
pub fn macroexpand_1(form: &Value) -> Result<Option<Value>, String> {
    // eval.c `Fmacroexpand': a head whose definition is a MACRO autoload (TYPE `t'
    // or `macro') is loaded first, then expanded as the macro it defined.
    let pending = with_host(|h| {
        let head = h.list_vec(form)?.into_iter().next()?;
        let fundef = h.indirect_autoload(&head)?;
        let ty = h.list_vec(&fundef)?.get(4).cloned()?;
        el_truthy(&ty).then_some((head, fundef))
    });
    if let Some((head, fundef)) = pending {
        let loader = with_host(|h| h.intern("autoload-do-load"));
        let macro_only = with_host(|h| h.intern("macro"));
        call_function(&loader, &[fundef, head, macro_only])?;
    }
    let info = with_host(|h| {
        let elems = h.list_vec(form)?;
        if elems.is_empty() {
            return None;
        }
        match h.resolve_function(&elems[0]) {
            Ok(Resolved::Closure {
                params,
                body,
                is_macro: true,
                env,
                dynamic,
                object,
            }) => Some((params, body, env, dynamic, object, elems[1..].to_vec())),
            _ => None,
        }
    });
    match info {
        Some((params, body, env, dynamic, object, args)) => {
            // `funcall_lambda`'s arity check names the expander itself: an
            // uncaught `(m 1)` for `(defmacro m (a b) a)` is
            // `(wrong-number-of-arguments #[(a b) (a) (t)] 1)`.
            let max = params.required.len() + params.optional.len();
            if args.len() < params.required.len() || (params.rest.is_none() && args.len() > max) {
                return Err(with_host(|h| {
                    h.signal_macro_wrong_nargs(&object, &params, args.len())
                }));
            }
            with_host(|h| h.watch_captured_env(&object, &env));
            Ok(Some(run_closure(&params, &body, env, dynamic, &args)?))
        }
        None => Ok(None),
    }
}

/// Faithful `subr.el` expansions for the two intrinsic macros elisprs lowers as
/// compiler special forms (`when`/`unless`). Because the compiler intercepts
/// them by name they have no closure for [`macroexpand_1`] to find, so the
/// `macroexpand`/`macroexpand-1`/`macroexpand-all` builtins consult this to
/// reproduce Emacs's macro output. Returns `None` for any other head, and for a
/// head the user has shadowed with a real macro (that closure wins in the
/// callers, which try [`macroexpand_1`] first).
///
/// Emacs 30.2 `subr.el`:
/// ```elisp
/// (defmacro when   (cond &rest body) (list 'if cond (cons 'progn body)))
/// (defmacro unless (cond &rest body) (cons 'if (cons cond (cons nil body))))
/// ```
pub fn expand_intrinsic_macro(form: &Value) -> Result<Option<Value>, String> {
    with_host(|h| {
        let Some(elems) = h.list_vec(form) else {
            return Ok(None);
        };
        if elems.is_empty() {
            return Ok(None);
        }
        let Some(name) = h.sym_name(&elems[0]) else {
            return Ok(None);
        };
        // Both lambda lists are `(cond &rest body)`, so a call with no COND
        // is rejected by the byte-compiled expander before it runs:
        // `(wrong-number-of-arguments (1 . 1) 0)`.
        if elems.len() == 1 && matches!(name.as_str(), "when" | "unless") {
            return Err(h.signal_intrinsic_macro_wrong_nargs());
        }
        let body = &elems[2.min(elems.len())..];
        let cond = elems.get(1).cloned().unwrap_or(Value::Undef);
        // An EMPTY body is a different expansion in both macros. subr.el:
        //
        //   (if body (list 'if cond (cons 'progn body))
        //     (macroexp-warn-and-return … (list 'progn cond nil) …))
        //
        // so `(macroexpand '(when x))` is `(progn x nil)`, not `(if x (progn))`,
        // and `(macroexpand '(unless x))` is `(progn x nil)`, not `(if x nil)`.
        // The value is the same either way — the point is that COND is still
        // evaluated and the form answers nil — but the expansion is observable
        // through `macroexpand`, and the warning is what tells a reader the
        // empty body was a mistake. (The warning itself is not emitted here:
        // `macroexp-warn-and-return` needs the byte-compiler's diagnostic
        // channel, which this tree does not model.)
        let empty_body = body.is_empty();
        Ok(match name.as_str() {
            // subr.el: (defmacro lambda (&rest cdr) (list 'function (cons 'lambda cdr)))
            "lambda" => {
                let function_sym = h.intern("function");
                Some(h.list_from(vec![function_sym, form.clone()]))
            }
            // (if COND (progn BODY...)), or (progn COND nil) with no body.
            "when" => {
                if empty_body {
                    let progn_sym = h.intern("progn");
                    return Ok(Some(h.list_from(vec![progn_sym, cond, Value::Undef])));
                }
                let if_sym = h.intern("if");
                let mut progn = vec![h.intern("progn")];
                progn.extend_from_slice(body);
                let progn = h.list_from(progn);
                Some(h.list_from(vec![if_sym, cond, progn]))
            }
            // (if COND nil BODY...) — nil is `Value::Undef`.
            "unless" => {
                if empty_body {
                    let progn_sym = h.intern("progn");
                    return Ok(Some(h.list_from(vec![progn_sym, cond, Value::Undef])));
                }
                let mut out = vec![h.intern("if"), cond, Value::Undef];
                out.extend_from_slice(body);
                Some(h.list_from(out))
            }
            _ => None,
        })
    })
}

/// Fully expand macros in `form` (top-level to fixpoint, then recursively into
/// sub-forms), without descending into quoted data or into positions that are
/// not expression forms. Run before lowering.
///
/// Special forms with irregular shapes are handled explicitly so their
/// non-expression subparts are never mistaken for macro calls: a `let` binding
/// `(VAR INIT)` must not have `VAR` expanded, which matters because a symbol can
/// be *both* a special variable and a macro (e.g. `delay-mode-hooks`) — expanding
/// the binding head there loops forever.
pub fn macroexpand_all(form: &Value) -> Result<Value, String> {
    macroexpand_all_impl(form, Walk::Load, &Value::Undef)
}

/// Which of Emacs's three macro walks [`macroexpand_all_impl`] performs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// `load`'s eager `internal-macroexpand-for-load`, i.e. `macroexpand-all`
    /// ahead of lowering: compiler macros apply and `when`/`unless` unfold,
    /// so a closure's printed body is the expanded one
    /// (`#[(x) ((if x (progn y))) ((y . 1))]`). A COND-less `(when)` is left
    /// for the compiler, which signals its arity error only if it runs.
    Load,
    /// eval.c `eval_sub` under the `eval` builtin: no compiler macros, no
    /// `when`/`unless` unfolding, and an expander's failure is deferred to
    /// the point the call is reached.
    Eval,
    /// The `macroexpand-all` builtin: everything unfolds, and every failure
    /// signals at once.
    Builtin,
}

/// [`macroexpand_all`] for the `eval` builtin, which does NOT apply compiler
/// macros.
///
/// Emacs's `eval` walks the form itself; only `macroexpand-all` — and so
/// `load`, through `internal-macroexpand-for-load` — runs
/// `macroexp--compiler-macro`. The difference is observable, and it is the
/// whole reason `add-to-list` works on a lexical variable in a loaded file and
/// not through `eval`:
///
/// ```text
/// (eval '(let ((l nil)) (add-to-list 'l 1) l) t)   ; (void-variable l)
/// ```
pub fn macroexpand_all_for_eval(form: &Value) -> Result<Value, String> {
    macroexpand_all_impl(form, Walk::Eval, &Value::Undef)
}

/// `macroexpand-all` as the elisp builtin exposes it: identical to
/// [`macroexpand_all`] except that a COND-less `(when)` / `(unless)` signals
/// its arity error during the walk, as the expander does in Emacs, instead of
/// being left for the compiler to signal when the form runs.
pub fn macroexpand_all_builtin(form: &Value, env: &Value) -> Result<Value, String> {
    // macroexp.el binds `macroexpand-all-environment' around the walk, so an
    // expander that expands its own body (`cl-tagbody', `cl-macrolet') sees
    // the environment it was called under.
    let depth = with_host(|h| {
        let d = h.specdepth();
        let sym = h.intern("macroexpand-all-environment");
        let _ = h.specbind(&sym, env.clone());
        d
    });
    let out = macroexpand_all_impl(form, Walk::Builtin, env);
    with_host(|h| h.unbind_to(depth));
    out
}

/// macroexp.el `internal-macroexpand-for-load`, which `load` runs over each
/// top-level form before evaluating it: the whole form is `macroexpand-all`ed
/// up front, and an error raised by an expander becomes
/// `(error "Eager macro-expansion failure: %S" ERR)` — signalled before any of
/// the form runs, so a `condition-case` inside the form does not see it. A
/// `throw` is not an error and passes through.
pub fn macroexpand_for_load(form: &Value) -> Result<Value, String> {
    macroexpand_all_builtin(form, &Value::Undef).map_err(|err| {
        if err == "--throw--" {
            return err;
        }
        with_host(|h| {
            let obj = h
                .take_pending_error(&err)
                .unwrap_or_else(|| h.make_error_object(&err));
            let text = format!("Eager macro-expansion failure: {}", h.print(&obj, true));
            let msg = format!("error: {text}");
            let sym = h.intern("error");
            let s = h.new_string(&text);
            let data = h.list_from(vec![s]);
            let obj = h.cons(sym, data);
            h.set_pending_error(&msg, obj);
            msg
        })
    })
}

/// `v`'s elements when it is a `(lambda ARGLIST . BODY)` form, else None.
fn lambda_parts(v: Option<&Value>) -> Option<Vec<Value>> {
    let v = v?;
    with_host(|h| {
        let parts = h.list_vec(v)?;
        (parts.len() >= 2 && h.sym_name(parts.first()?).as_deref() == Some("lambda"))
            .then_some(parts)
    })
}

/// Expand a `(lambda ARGLIST . BODY)` form's BODY, keeping the bare `lambda`
/// head. The ARGLIST is a parameter list, not code — a parameter named after a
/// macro (e.g. `rx`) must NOT be macroexpanded — and the `function` wrapper is
/// added by whichever caller wants it, so this never double-wraps.
fn expand_lambda_bare(elems: &[Value], walk: Walk, env: &Value) -> Result<Value, String> {
    let mut out = Vec::with_capacity(elems.len());
    out.push(elems[0].clone());
    out.push(elems[1].clone()); // ARGLIST, untouched
    for e in &elems[2..] {
        out.push(macroexpand_all_impl(e, walk, env)?);
    }
    let lam = with_host(|h| h.list_from(out));
    if let (Walk::Eval, Value::Obj(id)) = (walk, &lam) {
        with_host(|h| h.eval_lambda_raw.insert(*id, elems[2..].to_vec()));
    }
    Ok(lam)
}

/// Apply the head symbol's COMPILER MACRO, if it has one.
///
/// A compiler macro is a rewrite a function may declare for its own call sites
/// (`(declare (compiler-macro …))`, stored as the symbol's `compiler-macro`
/// function property). Emacs applies them in `macroexp--expand-all`, which is
/// why the same form answers differently through `load` and through plain
/// `eval`:
///
/// ```text
/// (eval '(let ((l nil)) (add-to-list 'l 1) l) t)   ; (void-variable l)
/// (macroexpand-all '(let ((l nil)) (add-to-list 'l 1) l))
///   ; => (let ((l nil)) (if (member 1 l) l (setq l (cons 1 l))) l)
/// ```
///
/// The handler is called as `(HANDLER FORM . ARGS)` and may answer FORM itself
/// to decline, which is how `add-to-list`'s handler passes a dynamic variable
/// through to the ordinary function.
fn apply_compiler_macro(form: &Value) -> Result<Option<Value>, String> {
    let handler = with_host(|h| {
        let elems = h.list_vec(form)?;
        let head = elems.first()?;
        // Only a symbol head can carry the property, and a macro has already
        // been expanded by the time this runs. `compiler_macros` is the cheap
        // pre-filter that keeps the elisp lookup off every call form.
        let id = match head {
            Value::Obj(id) if h.compiler_macros.contains(id) => *id,
            _ => return None,
        };
        let _ = id;
        // During the early prelude `function-get` is interned but not yet
        // fbound; there are no compiler macros to find then either.
        let getter = h.find_symbol("function-get")?;
        h.resolve_function(&getter).ok()?;
        Some((getter, head.clone(), elems[1..].to_vec()))
    });
    let Some((getter, head, args)) = handler else {
        return Ok(None);
    };
    let prop = with_host(|h| h.intern("compiler-macro"));
    let Ok(cm) = call_function(&getter, &[head, prop]) else {
        return Ok(None);
    };
    if !el_truthy(&cm) {
        return Ok(None);
    }
    let mut call = vec![form.clone()];
    call.extend(args);
    // `macroexp--compiler-macro` catches a handler's error and keeps the
    // original form; a broken handler must not take the whole expansion down.
    let Ok(out) = call_function(&cm, &call) else {
        return Ok(None);
    };
    // A handler that answers its own argument declined.
    if with_host(|h| h.values_eq(&out, form)) {
        return Ok(None);
    }
    Ok(Some(out))
}

/// The form that replays a macro expander's failure at the point the macro
/// call is evaluated, for the lazy `eval` walk (see [`macroexpand_all_impl`]).
///
/// An error becomes `(signal 'SYMBOL 'DATA)` with the expander's own error
/// object, so a handler sees the same DATA. A `throw` becomes `(throw 'TAG
/// 'VALUE)`: one aimed at a `catch` already active when the walk ran is still
/// aimed at it, and one that found no `catch` then (`no-catch`) is thrown again
/// at run time, where a `catch` inside the evaluated form can now receive it —
/// `(eval '(catch 'x (list 1 (THROWING-MACRO))))` is the thrown value in Emacs.
/// With no `catch` at run time either, `throw` signals the same `no-catch`.
fn deferred_expansion_failure(err: String) -> Value {
    with_host(|h| {
        let quote = h.intern("quote");
        let thrown = if err == "--throw--" {
            h.pending_throw.take()
        } else {
            None
        };
        let (head, a, b) = match thrown {
            Some((tag, val)) => (h.intern("throw"), tag, val),
            None => {
                let obj = h
                    .take_pending_error(&err)
                    .unwrap_or_else(|| h.make_error_object(&err));
                let (sym, data) = match h.obj(&obj) {
                    Some(Obj::Cons(a, d)) => (a.clone(), d.clone()),
                    _ => (h.intern("error"), Value::Undef),
                };
                let no_catch = h.sym_name(&sym).as_deref() == Some("no-catch");
                match h.list_vec(&data) {
                    Some(d) if no_catch && d.len() == 2 => {
                        (h.intern("throw"), d[0].clone(), d[1].clone())
                    }
                    _ => (h.intern("signal"), sym, data),
                }
            }
        };
        let qa = h.list_from(vec![quote.clone(), a]);
        let qb = h.list_from(vec![quote, b]);
        h.list_from(vec![head, qa, qb])
    })
}

/// `(when)` / `(unless)` with no COND: the form the compiler lowers to its
/// run-time arity signal, so the [`Walk::Load`] walk leaves it as written.
fn is_condless_when(form: &Value) -> bool {
    with_host(|h| {
        h.list_vec(form).is_some_and(|v| {
            v.len() == 1 && matches!(h.sym_name(&v[0]).as_deref(), Some("when" | "unless"))
        })
    })
}

fn macroexpand_all_impl(form: &Value, walk: Walk, env: &Value) -> Result<Value, String> {
    let mut f = form.clone();
    let symbol_macros = has_symbol_macros(env);
    loop {
        if let Some(e) = resolve_special_form_alias(&f) {
            f = e;
        }
        if symbol_macros {
            // The `lambda` macro: its variables hide symbol macros only in the
            // `#'(lambda ...)` it expands to.
            if with_host(|h| h.car_name(&f).as_deref() == Some("lambda")) {
                f = with_host(|h| {
                    let function = h.intern("function");
                    h.list_from(vec![function, f.clone()])
                });
            }
            let e = symbol_macroexpand_1(&f, env)?;
            if !with_host(|h| h.values_eq(&e, &f)) {
                f = e;
                continue;
            }
        }
        match env_expand(&f, env)? {
            EnvHit::Expanded(e) => {
                let same = with_host(|h| h.values_eq(&e, &f));
                f = e;
                if same {
                    break;
                }
                continue;
            }
            EnvHit::Shadowed => break,
            EnvHit::Miss => {}
        }
        match macroexpand_1(&f) {
            Ok(Some(e)) => {
                f = e;
                continue;
            }
            Ok(None) => {}
            // The `eval` walk (the only caller that skips compiler macros) is
            // eval.c `eval_sub`, which expands a macro call only when the call
            // is REACHED: `(eval '(if nil (BROKEN-MACRO) 'ok))` is `ok`, and a
            // `condition-case` in the same form catches the expander's error.
            Err(e) if walk == Walk::Eval => return Ok(deferred_expansion_failure(e)),
            Err(e) => return Err(e),
        }
        let unfold_intrinsics = match walk {
            Walk::Eval => false,
            Walk::Load => !is_condless_when(&f),
            Walk::Builtin => true,
        };
        if unfold_intrinsics {
            if let Some(e) = expand_intrinsic_macro(&f)? {
                f = e;
                continue;
            }
        }
        if walk != Walk::Eval {
            if let Some(e) = direct_call(&f) {
                f = e;
                continue;
            }
            if let Some(e) = apply_compiler_macro(&f)? {
                f = e;
                continue;
            }
        }
        break;
    }
    let elems = with_host(|h| {
        if matches!(h.obj(&f), Some(Obj::Cons(..))) {
            h.list_vec(&f)
        } else {
            None
        }
    });
    let Some(elems) = elems else { return Ok(f) };
    if elems.is_empty() {
        return Ok(f);
    }
    let head = with_host(|h| h.sym_name(&elems[0]));
    // A special form whose argument count its `DEFUN` rejects is left exactly
    // as written, so the compiler still sees the count it must signal on.
    //
    // Expanding it is not merely pointless, it is unsound: each arm below reads
    // the positions the form is DECLARED to have, and `(let)` has none of them
    // — the `let` arm sliced `elems[2..]` of a one-element list and panicked the
    // interpreter thread outright ("range start index 2 out of range for slice
    // of length 1"). Normalizing instead of skipping would be worse than the
    // panic: it would manufacture the missing arguments and hide the count that
    // `(wrong-number-of-arguments let 0)` has to report.
    if let Some(n) = head.as_deref() {
        if crate::compiler::special_form_arity_error(n, elems.len() - 1).is_some() {
            return Ok(f);
        }
    }
    match head.as_deref() {
        // Quoted data is never expanded.
        Some("quote") => Ok(f),
        // `#'(lambda ...)` is not quoted data: the body is code and Emacs's
        // `macroexp--expand-all` expands it (`(macroexpand-all '#'(lambda ()
        // (when 1 2)))` is `#'(lambda nil (if 1 (progn 2)))`). `#'SYMBOL` is.
        Some("function") => {
            let Some(inner) = lambda_parts(elems.get(1)) else {
                return Ok(f);
            };
            // Expand the lambda BARE — `expand_lambda_bare` does not re-add the
            // wrapper, so `#'(lambda ...)` cannot come back as
            // `#'#'(lambda ...)`.
            let lam = expand_lambda_bare(&inner, walk, env)?;
            Ok(with_host(|h| h.list_from(vec![elems[0].clone(), lam])))
        }
        // Binding forms: expand each binding's INIT (never the VAR, which may name
        // a macro) and the body forms; keep the head and the binding names as-is.
        Some(kw @ ("let" | "let*")) => {
            let bindings = with_host(|h| h.list_vec(elems.get(1).unwrap_or(&Value::Undef)));
            let new_bindings = match bindings {
                Some(bs) => {
                    let mut out = Vec::with_capacity(bs.len());
                    for bd in &bs {
                        // A bare symbol binding stays as-is; a `(VAR INIT...)`
                        // list has only its INIT expressions expanded.
                        let parts = with_host(|h| {
                            if matches!(h.obj(bd), Some(Obj::Cons(..))) {
                                h.list_vec(bd)
                            } else {
                                None
                            }
                        });
                        match parts {
                            Some(parts) if !parts.is_empty() => {
                                let mut np = Vec::with_capacity(parts.len());
                                np.push(parts[0].clone()); // VAR, untouched
                                for p in &parts[1..] {
                                    np.push(macroexpand_all_impl(p, walk, env)?);
                                }
                                out.push(with_host(|h| h.list_from(np)));
                            }
                            _ => out.push(bd.clone()),
                        }
                    }
                    with_host(|h| h.list_from(out))
                }
                None => elems.get(1).cloned().unwrap_or(Value::Undef),
            };
            let mut out = Vec::with_capacity(elems.len());
            out.push(elems[0].clone());
            out.push(new_bindings);
            for e in &elems[2..] {
                out.push(macroexpand_all_impl(e, walk, env)?);
            }
            let _ = kw;
            Ok(with_host(|h| h.list_from(out)))
        }
        // `(lambda ARGLIST . BODY)`: the ARGLIST is a parameter list, not code —
        // a parameter named after a macro (e.g. `rx`) must NOT be macroexpanded.
        // Keep head + ARGLIST verbatim; expand only the body forms.
        //
        // `lambda` is a MACRO in Emacs (subr.el: `(list 'function (cons 'lambda
        // cdr))`), so expansion also wraps it: `(macroexpand-all '(list (lambda
        // () n)))` is `(list #'(lambda nil n))`. That wrapper is observable —
        // `cconv-make-interpreted-closure` stores the expanded body, so a
        // closure whose body contains a nested `lambda` PRINTS the `#'`.
        Some("lambda") if elems.len() >= 2 => {
            let lam = expand_lambda_bare(&elems, walk, env)?;
            Ok(with_host(|h| {
                let fsym = h.intern("function");
                h.list_from(vec![fsym, lam])
            }))
        }
        // `(defun|defmacro NAME ARGLIST . BODY)`: same protection for the ARGLIST
        // (and NAME); only the body forms are expression positions.
        Some(construct @ ("defun" | "defmacro")) if elems.len() >= 3 => {
            // Faithful byte-run.el `declare' handling: `defun'/`defmacro' are
            // macros in Emacs that process the `(declare ...)' specs (registering
            // gv-setters, obsolete/indent/doc-string props, …).  elisprs keeps
            // them as compiler special forms, so we delegate to the prelude bridge
            // `elisprs--expand-defun-declarations', which returns a rewritten
            // definition threading each spec's runtime side-effect form after it.
            // Guarded on fboundp so early-prelude defuns (compiled before the
            // bridge is defined) keep the pre-bridge behavior — no bootstrap cycle.
            let bridge_ready = with_host(|h| {
                let s = h.intern("elisprs--expand-defun-declarations");
                h.is_fbound(&s)
            });
            if bridge_ready {
                let (bridge, cons_sym, name, arglist, body_list) = with_host(|h| {
                    let bridge = h.intern("elisprs--expand-defun-declarations");
                    let cons_sym = h.intern(construct);
                    let body_list = h.list_from(elems[3..].to_vec());
                    (
                        bridge,
                        cons_sym,
                        elems[1].clone(),
                        elems[2].clone(),
                        body_list,
                    )
                });
                let replaced = call_function(&bridge, &[cons_sym, name, arglist, body_list])?;
                // Non-nil ⇒ BODY had a `declare'; expand the rewritten form (its
                // inner defun has the `declare' stripped, so this does not recurse).
                if el_truthy(&replaced) {
                    return macroexpand_all_impl(&replaced, walk, env);
                }
            }
            // Too early for the bridge: keep the form so the prelude can replay
            // its `declare` (indent, doc-string, gv-setter, …) once the handlers
            // exist, and drop the `declare` from the body as byte-run.el's
            // `defun`/`defmacro` do. It can only follow the optional docstring,
            // so the first two body forms are all that matter.
            let early_declare = if bridge_ready {
                None
            } else {
                with_host(|h| {
                    let declare = h.intern("declare");
                    let at = (3..elems.len().min(5)).find(|&i| {
                        h.list_vec(&elems[i])
                            .and_then(|l| l.first().cloned())
                            .is_some_and(|head| head == declare)
                    });
                    if at.is_some() {
                        h.early_declarations.push(f.clone());
                    }
                    at
                })
            };
            let mut out = Vec::with_capacity(elems.len());
            out.push(elems[0].clone());
            out.push(elems[1].clone()); // NAME, untouched
            out.push(elems[2].clone()); // ARGLIST, untouched
            for (i, e) in elems.iter().enumerate().skip(3) {
                if Some(i) != early_declare {
                    out.push(macroexpand_all_impl(e, walk, env)?);
                }
            }
            // byte-run.el: a body left empty (or only a docstring) by removing
            // the `declare` becomes `(nil)`.
            if early_declare.is_some() {
                let doc = out.len() > 3 && with_host(|h| h.is_string(&out[3]));
                if out.len() == 3 + doc as usize {
                    out.push(Value::Undef);
                }
            }
            let def = with_host(|h| h.list_from(out));
            if let (Walk::Eval, Value::Obj(id)) = (walk, &def) {
                with_host(|h| h.eval_lambda_raw.insert(*id, elems[3..].to_vec()));
            }
            Ok(def)
        }
        // macroexp.el: `(cond . ,clauses)` expands every element of every clause
        // as a form (`macroexp--all-clauses`), the condition included, so a
        // `(lambda ...)` condition becomes `#'(lambda ...)`. A non-list clause
        // is kept as it is.
        Some("cond") => {
            let mut out = Vec::with_capacity(elems.len());
            out.push(elems[0].clone());
            for clause in &elems[1..] {
                match with_host(|h| h.list_vec(clause)) {
                    Some(forms) if !forms.is_empty() => {
                        let mut nc = Vec::with_capacity(forms.len());
                        for f in &forms {
                            nc.push(macroexpand_all_impl(f, walk, env)?);
                        }
                        out.push(with_host(|h| h.list_from(nc)));
                    }
                    _ => out.push(clause.clone()),
                }
            }
            Ok(with_host(|h| h.list_from(out)))
        }
        _ => {
            let mut out = Vec::with_capacity(elems.len());
            for (i, e) in elems.iter().enumerate() {
                // A lambda in HEAD position keeps its bare `lambda` head:
                // `(macroexpand-all '((lambda (x) x) 5))` is
                // `((lambda (x) x) 5)` in Emacs, and `(#'(lambda (x) x) 5)`
                // would be `invalid-function` — `#'(lambda …)` is a form that
                // evaluates to a closure, not a closure.
                let expanded = match (i == 0).then(|| lambda_parts(Some(e))).flatten() {
                    Some(parts) => expand_lambda_bare(&parts, walk, env)?,
                    None => macroexpand_all_impl(e, walk, env)?,
                };
                // A `defmacro' among sibling forms has to take effect BEFORE its
                // siblings are expanded, or a macro defined and used in the same
                // enclosing form is unusable: expansion of `(progn (defmacro m …)
                // (m 1))' reached `(m 1)' while `m' still had no function cell, so
                // it compiled as a call and failed at run time with "macro called
                // as a function". Emacs's interpreter never sees this because it
                // evaluates `progn' forms one at a time, and its byte-compiler
                // evaluates `defmacro' at compile time for exactly this reason.
                //
                // The form is already fully expanded, so compiling it here cannot
                // re-enter expansion. Running it only writes the macro's function
                // cell — the enclosing form still contains the `defmacro', which
                // installs the identical definition again when it runs.
                if is_defmacro_form(e) {
                    if let Ok(chunk) = with_host(|h| crate::compiler::compile_top(h, &expanded)) {
                        let _ = run_chunk(chunk);
                    }
                }
                out.push(expanded);
            }
            Ok(with_host(|h| h.list_from(out)))
        }
    }
}

/// True when FORM is literally `(defmacro NAME ARGLIST …)`.
fn is_defmacro_form(form: &Value) -> bool {
    with_host(|h| {
        let Some(Obj::Cons(head, _)) = h.obj(form) else {
            return false;
        };
        let head = head.clone();
        h.sym_name(&head).as_deref() == Some("defmacro")
    })
}

/// lread.c `lisp_file_lexical_cookie` + `get_lexical_binding`: the value
/// `load` binds `lexical-binding` to while a file's forms run. The cookie is
/// the `lexical-binding:` variable of a `-*- … -*-` comment on the first line
/// (the second, after a `#!` line); any value but `nil` means t. A file
/// without one is evaluated with nil (Emacs 31 also warns, on stderr only).
///
/// The binding is `specbind`'s, so in `*scratch*` — where
/// `lisp-interaction-mode` made `lexical-binding` local — it is that local
/// value that changes, as when Emacs loads a file with `-l`.
pub(crate) fn file_lexical_cookie(src: &str) -> bool {
    let mut lines = src.lines();
    let mut first = lines.next().unwrap_or("");
    if first.starts_with("#!") {
        first = lines.next().unwrap_or("");
    }
    if !first.starts_with(';') {
        return false;
    }
    let Some(start) = first.find("-*-") else {
        return false;
    };
    let rest = &first[start + 3..];
    let vars = rest.find("-*-").map_or(rest, |end| &rest[..end]);
    vars.split(';')
        .filter_map(|pair| pair.split_once(':'))
        .find(|(var, _)| var.trim() == "lexical-binding")
        .is_some_and(|(_, val)| val.trim() != "nil")
}

/// `(catch TAG THUNK)` — run the thunk; if a `throw` to a matching tag unwinds
/// out of it, return the thrown value; otherwise re-propagate.
/// Resolve a load candidate to an absolute path string, expanding `~/` and
/// making relative paths absolute against the process cwd (which the elisp
/// `default-directory` mirrors). No path is required to exist here.
pub(crate) fn load_abspath(candidate: &str) -> std::path::PathBuf {
    if let Some(rest) = candidate.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    let p = std::path::PathBuf::from(candidate);
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
    }
}

/// `(load FILE &optional NOERROR NOMESSAGE NOSUFFIX MUST-SUFFIX)` — port of
/// Emacs's `Fload`/`openp` semantics (behavior, not line numbers; this repo has
/// no vendored C).
///
/// Resolution: if FILE has a directory component (or is absolute/`~`), it is
/// used as-is; otherwise each directory in `load-path` is tried (falling back to
/// cwd when `load-path` is empty). For each base, suffixes are tried in order:
/// `.el`, `.el.gz`, the exact name, then its `.gz` variant (Emacs would try `.elc`
/// first, but elisprs emits no bytecode so no `.elc` ever exists). The `.gz`
/// variants are jka-compr's `load-file-rep-suffixes`; a resolved `.gz` file is
/// gunzipped in memory. NOSUFFIX limits the search to the exact name (and its
/// `.gz`); MUST-SUFFIX requires a `load-suffixes` extension (`.el`/`.el.gz` here).
///
/// While the file's forms run, `load-file-name`, `load-true-file-name` and
/// `load-in-progress` are dynamically bound and restored afterward — even if a
/// form errors (the specstack is unwound to the pre-load depth).
fn intrinsic_load(f: &Value, args: &[Value]) -> Result<Value, String> {
    let file = match args
        .first()
        .map(|v| (v, with_host(|h| h.str_text(v).map(str::to_string))))
    {
        Some((_, Some(s))) => s,
        Some((other, None)) => {
            return Err(format!(
                "wrong-type-argument: stringp {}",
                other.as_str_cow()
            ))
        }
        // The designator is threaded in rather than re-interned: Emacs reports
        // `load' for a direct `(load)' and `#<subr load>' for `(funcall #'load)',
        // which is the difference between the symbol the caller wrote and the
        // object `funcall' resolved -- and only the caller knows which it was.
        None => return Err(intrinsic_wrong_nargs(f, args.len())),
    };
    let noerror = args.get(1).is_some_and(el_truthy);
    let nosuffix = args.get(3).is_some_and(el_truthy);
    let must_suffix = args.get(4).is_some_and(el_truthy);

    // Suffixes to append, in Emacs's search order. Each `load-suffixes` entry is
    // crossed with `load-file-rep-suffixes` = `("" ".gz")` (jka-compr's compressed
    // variant — the stock Emacs lisp tree ships as `*.el.gz`), then the bare
    // rep-suffixes are appended for the exact-name pass. `.elc` is skipped —
    // elisprs writes no bytecode files. NOSUFFIX drops the load-suffixes; MUST-SUFFIX
    // drops the bare exact-name pass. Mirrors `Fget_load_suffixes` + `openp` order.
    let suffixes: &[&str] = if nosuffix {
        &["", ".gz"]
    } else if must_suffix {
        &[".el", ".el.gz"]
    } else {
        &[".el", ".el.gz", "", ".gz"]
    };

    // Base names: FILE alone if it carries a directory component, else each
    // `load-path` entry joined with FILE (cwd when `load-path` is empty/unset).
    let has_dir = file.contains('/') || file.starts_with('~');
    let bases: Vec<String> = if has_dir {
        vec![file.clone()]
    } else {
        let lp = with_host(|h| {
            let sym = h.intern("load-path");
            h.get_value(&sym).ok().and_then(|v| h.list_vec(&v))
        });
        let dirs: Vec<String> = lp
            .unwrap_or_default()
            .iter()
            .filter_map(|v| with_host(|h| h.str_text(v).map(str::to_string)))
            .collect();
        if dirs.is_empty() {
            vec![format!("./{file}")]
        } else {
            dirs.iter()
                .map(|d| {
                    if d.ends_with('/') {
                        format!("{d}{file}")
                    } else {
                        format!("{d}/{file}")
                    }
                })
                .collect()
        }
    };

    // First existing (base + suffix) wins.
    let mut resolved: Option<std::path::PathBuf> = None;
    'search: for base in &bases {
        for suf in suffixes {
            let cand = load_abspath(&format!("{base}{suf}"));
            if cand.is_file() {
                resolved = Some(cand);
                break 'search;
            }
        }
    }

    // A library bundled from the Emacs tree answers when no file on
    // `load-path` does, as Emacs's own `lisp/` directory is its last entry.
    let bundled = if resolved.is_none() {
        crate::bundled::find(&file)
    } else {
        None
    };

    let (src, path_text) = match (resolved, bundled) {
        (Some(path), _) => {
            // Read the resolved file. A `.gz` target is decompressed in memory
            // (jka-compr does the same via `load` -> `insert-file-contents` ->
            // `jka-compr-insert`), so a stock `*.el.gz` library evaluates
            // identically to its `.el` form.
            let src = if path.extension().and_then(|e| e.to_str()) == Some("gz") {
                let bytes = std::fs::read(&path).map_err(|e| {
                    format!("file-error: Cannot open load file: {}: {e}", path.display())
                })?;
                let mut dec = flate2::read::GzDecoder::new(&bytes[..]);
                let mut s = String::new();
                std::io::Read::read_to_string(&mut dec, &mut s)
                    .map_err(|e| format!("file-error: uncompressing {}: {e}", path.display()))?;
                s
            } else {
                std::fs::read_to_string(&path).map_err(|e| {
                    format!("file-error: Cannot open load file: {}: {e}", path.display())
                })?
            };
            (src, path.to_string_lossy().into_owned())
        }
        (None, Some(lib)) => (lib.source.to_string(), crate::bundled::virtual_path(lib)),
        (None, None) => {
            if noerror {
                return Ok(Value::Undef);
            }
            // lread.c `Fload`: `report_file_error ("Cannot open load file",
            // file)` with errno ENOENT, FILE as given (not expanded).
            let enoent = std::io::Error::from_raw_os_error(libc::ENOENT);
            return Err(with_host(|h| {
                crate::builtins::report_file_errno(h, "Cannot open load file", &[&file], &enoent)
            }));
        }
    };
    let abs = with_host(|h| h.new_string(path_text));

    // Dynamically bind the load vars, remembering the pre-load specstack depth
    // so we can unwind them even if a form errors.
    let depth = with_host(|h| {
        let d = h.specdepth();
        let lfn = h.intern("load-file-name");
        let ltn = h.intern("load-true-file-name");
        let lip = h.intern("load-in-progress");
        let _ = h.specbind(&lfn, abs.clone());
        let _ = h.specbind(&ltn, abs.clone());
        let _ = h.specbind(&lip, Value::Bool(true));
        let lb = h.intern("lexical-binding");
        let _ = h.specbind(&lb, Value::Bool(file_lexical_cookie(&src)));
        d
    });

    // `load-with-code-conversion` reads the file through a buffer of its own and
    // kills it on the way out (`unwind-protect`), so a nested load is visible in
    // `(buffer-list)` while it runs and gone afterward.
    let load_buf = with_host(|h| h.open_load_buffer(&src, false));
    let load_obj = with_host(|h| h.buffer_object(load_buf));
    let result = crate::run_top_forms(&src, Some(load_obj), None);
    with_host(|h| {
        let obj = h.buffer_object(load_buf);
        h.kill_buffer(Some(&obj));
        h.unbind_to(depth);
    });

    result.map(|_| Value::Bool(true))
}

fn intrinsic_catch(args: &[Value]) -> Result<Value, String> {
    let tag = args.first().cloned().unwrap_or(Value::Undef);
    let thunk = args.get(1).cloned().unwrap_or(Value::Undef);
    with_host(|h| h.catch_tags.push(tag.clone()));
    let result = call_function(&thunk, &[]);
    with_host(|h| {
        h.catch_tags.pop();
    });
    match result {
        Ok(v) => Ok(v),
        Err(e) => {
            let pend = with_host(|h| h.pending_throw.clone());
            match pend {
                Some((ttag, tval)) if with_host(|h| h.values_eq(&ttag, &tag)) => {
                    with_host(|h| h.pending_throw = None);
                    Ok(tval)
                }
                _ => Err(e), // not our throw (or a real error): keep unwinding
            }
        }
    }
}

/// `(unwind-protect BODY-THUNK CLEANUP-THUNK)` — always run cleanup, preserving
/// an in-flight throw across it, then propagate the body's result.
fn intrinsic_unwind(args: &[Value]) -> Result<Value, String> {
    let body = args.first().cloned().unwrap_or(Value::Undef);
    let cleanup = args.get(1).cloned().unwrap_or(Value::Undef);
    let r = call_function(&body, &[]);
    let (saved, signaled) = with_host(|h| (h.pending_throw.take(), h.signaled.take()));
    let cleanup_r = call_function(&cleanup, &[]);
    with_host(|h| {
        if cleanup_r.is_ok() {
            h.signaled = signaled;
        }
        if h.pending_throw.is_none() {
            h.pending_throw = saved;
        }
    });
    // A cleanup that itself signals SUPERSEDES whatever the body was doing —
    // eval.c runs the unwind handler outside the body's protection, so its error
    // propagates and the body's in-flight error is dropped. Discarding it here
    // (`let _ =`) made `(condition-case e (unwind-protect (error "in")
    // (error "cleanup")) (error (cadr e)))` answer "in" where Emacs answers
    // "cleanup", and silently swallowed every failure inside a cleanup form.
    cleanup_r?;
    r
}

/// The condition symbol of the error `e` and its `error-conditions` chain
/// (itself and its parents, via `define-error`).
fn signal_conditions(e: &str) -> (String, Vec<String>) {
    // Prefer the structured error object's symbol over the message string.
    let esym: String = with_host(|h| {
        let obj = h
            .pending_error
            .as_ref()
            .filter(|(m, _)| m == e)
            .map(|(_, eo)| eo.clone())?;
        match h.obj(&obj) {
            Some(Obj::Cons(car, _)) => {
                let car = car.clone();
                h.sym_name(&car)
            }
            _ => None,
        }
    })
    .unwrap_or_else(|| e.split(':').next().unwrap_or("error").trim().to_string());
    // The signaled symbol's `error-conditions` (itself + parents, via
    // define-error); a handler matches any condition on this chain.
    let getfn = with_host(|h| h.intern("get"));
    let symv = with_host(|h| h.intern(&esym));
    let propv = with_host(|h| h.intern("error-conditions"));
    let mut signal_conditions: Vec<String> = call_function(&getfn, &[symv, propv])
        .ok()
        .and_then(|v| with_host(|h| h.list_vec(&v)))
        .map(|items| with_host(|h| items.iter().filter_map(|x| h.sym_name(x)).collect()))
        .unwrap_or_default();
    // `overflow-error`/`range-error` are signalled by float-rounding subrs
    // but their `define-error` chain lives in the elisp prelude, which may
    // not register them; supply Emacs's fixed parent chain so an
    // `arith-error`/`range-error` handler still catches an overflow.
    if signal_conditions.is_empty() {
        let chain: &[&str] = match esym.as_str() {
            "overflow-error" => &["overflow-error", "range-error", "arith-error", "error"],
            "range-error" => &["range-error", "arith-error", "error"],
            _ => &[],
        };
        signal_conditions = chain.iter().map(|s| s.to_string()).collect();
    }
    (esym, signal_conditions)
}

/// Whether a handler's CONDITIONS -- a symbol or a list of symbols -- name the
/// signaled condition, one of its parents, or `t`.
fn condition_matches(conditions: &Value, esym: &str, chain: &[String]) -> bool {
    let conds: Vec<String> = with_host(|h| match h.sym_name(conditions) {
        Some(name) => vec![name],
        None => h
            .list_vec(conditions)
            .map(|items| items.iter().filter_map(|x| h.sym_name(x)).collect())
            .unwrap_or_default(),
    });
    // An `error' handler is NOT a catch-all: it matches only signals whose
    // `error-conditions' chain contains `error'. `quit' is the case that proves
    // it -- data.c seeds it with conditions (quit), so `(condition-case nil
    // (signal 'quit nil) (error 'c) (t 'top))' answers `top' in Emacs. Only `t'
    // is the real catch-all.
    //
    // When the chain is empty the signal came from an internal Rust error string
    // with no `define-error' registration; those are all ordinary errors, so
    // `error' still matches them.
    conds
        .iter()
        .any(|c| c == "t" || c == esym || chain.contains(c) || (c == "error" && chain.is_empty()))
}

/// One entry of the handler stack eval.c keeps in `handlerlist`.
#[derive(Clone)]
pub(crate) enum HandlerFrame {
    /// `handler-bind-1`: `(CONDITIONS, HANDLER)` pairs, called at signal time.
    Bind(Vec<(Value, Value)>),
    /// `condition-case`: the CONDITIONS it catches. It ends the search for a
    /// handler, so an outer `handler-bind` does not see what it catches.
    Case(Vec<Value>),
}

/// eval.c `signal_or_quit`: run the `handler-bind` handlers for the error `e`
/// before anything unwinds, innermost first, stopping at a `condition-case`
/// that catches it. A handler runs with its own frame and the ones inside it
/// muted. Returns `e`, or what a handler signalled or threw instead.
fn run_signal_handlers(e: String) -> String {
    let frames = with_host(|h| {
        let idle = h.pending_throw.is_some()
            || h.signaled.as_ref() == Some(&e)
            || !h
                .handlers
                .iter()
                .any(|f| matches!(f, HandlerFrame::Bind(_)));
        (!idle).then(|| h.handlers.clone())
    });
    let Some(frames) = frames else { return e };
    let (esym, chain) = signal_conditions(&e);
    let object = with_host(|h| {
        let object = h
            .take_pending_error(&e)
            .unwrap_or_else(|| h.make_error_object(&e));
        h.set_pending_error(&e, object.clone());
        object
    });
    'search: for (depth, frame) in frames.iter().enumerate().rev() {
        match frame {
            HandlerFrame::Case(conditions) => {
                if conditions
                    .iter()
                    .any(|c| condition_matches(c, &esym, &chain))
                {
                    break 'search;
                }
            }
            HandlerFrame::Bind(handlers) => {
                for (conditions, handler) in handlers {
                    if !condition_matches(conditions, &esym, &chain) {
                        continue;
                    }
                    with_host(|h| {
                        h.handlers.truncate(depth);
                        h.signaled = None;
                    });
                    let result = call_function(handler, std::slice::from_ref(&object));
                    with_host(|h| h.handlers = frames.clone());
                    if let Err(replacement) = result {
                        return replacement;
                    }
                }
            }
        }
    }
    with_host(|h| {
        h.set_pending_error(&e, object);
        h.signaled = Some(e.clone());
    });
    e
}

/// eval.c `Fhandler_bind_1`: `(handler-bind-1 BODYFUN [CONDITIONS HANDLER]...)`.
fn intrinsic_handler_bind(f: &Value, args: &[Value]) -> Result<Value, String> {
    let (body, pairs) = args
        .split_first()
        .ok_or_else(|| intrinsic_wrong_nargs(f, 0))?;
    if pairs.len() % 2 != 0 {
        return Err("error: Trailing CONDITIONS without HANDLER in `handler-bind`".to_string());
    }
    let pairs: Vec<(Value, Value)> = pairs
        .chunks(2)
        .filter(|p| el_truthy(&p[0]))
        .map(|p| (p[0].clone(), p[1].clone()))
        .collect();
    let depth = with_host(|h| {
        h.handlers.push(HandlerFrame::Bind(pairs));
        h.handlers.len() - 1
    });
    let result = call_function(body, &[]);
    with_host(|h| h.handlers.truncate(depth));
    result
}

/// `(condition-case VAR BODY-THUNK HANDLERS)` where HANDLERS is a list of
/// `(CONDITION HANDLER-THUNK)`. Catches *errors* (not throws); binds VAR to the
/// error object while the matching handler runs.
fn intrinsic_condition_case(args: &[Value]) -> Result<Value, String> {
    let var = args.first().cloned().unwrap_or(Value::Undef);
    let body = args.get(1).cloned().unwrap_or(Value::Undef);
    let handlers = args.get(2).cloned().unwrap_or(Value::Undef);
    // Running the body forward: any leftover error object is stale.
    // The conditions caught here end a `handler-bind` search (`run_signal_handlers`).
    let depth = with_host(|h| {
        h.pending_error = None;
        let depth = h.handlers.len();
        if depth > 0 {
            let caught = h
                .list_vec(&handlers)
                .unwrap_or_default()
                .iter()
                .filter_map(|p| h.list_vec(p)?.first().cloned())
                .collect();
            h.handlers.push(HandlerFrame::Case(caught));
        }
        depth
    });
    let outcome = call_function(&body, &[]);
    with_host(|h| h.handlers.truncate(depth));
    match outcome {
        Ok(v) => {
            // A `(:success BODY…)` handler runs on normal return, with VAR bound
            // to the body's value.
            let hlist = with_host(|h| h.list_vec(&handlers)).unwrap_or_default();
            for hp in hlist {
                let parts = with_host(|h| h.list_vec(&hp)).unwrap_or_default();
                if parts.len() < 2 {
                    continue;
                }
                let cname = with_host(|h| h.sym_name(&parts[0])).unwrap_or_default();
                if cname == ":success" {
                    let depth = with_host(|h| {
                        let d = h.specdepth();
                        if matches!(h.obj(&var), Some(Obj::Symbol(_))) {
                            let _ = h.specbind(&var, v.clone());
                        }
                        d
                    });
                    let hr = call_function(&parts[1], &[]);
                    with_host(|h| h.unbind_to(depth));
                    return hr;
                }
            }
            Ok(v)
        }
        Err(e) => {
            // A throw is not an error — let it keep unwinding to its catch.
            if with_host(|h| h.pending_throw.is_some()) {
                return Err(e);
            }
            let (esym, signal_conditions) = signal_conditions(&e);
            let hlist = with_host(|h| h.list_vec(&handlers)).unwrap_or_default();
            for hp in hlist {
                let parts = with_host(|h| h.list_vec(&hp)).unwrap_or_default();
                if parts.len() < 2 {
                    continue;
                }
                if condition_matches(&parts[0], &esym, &signal_conditions) {
                    let depth = with_host(|h| {
                        h.signaled = None;
                        let d = h.specdepth();
                        if matches!(h.obj(&var), Some(Obj::Symbol(_))) {
                            // Bind to the real (SYMBOL . DATA) object when we have
                            // it; otherwise reconstruct one from the message.
                            let eobj = h
                                .take_pending_error(&e)
                                .unwrap_or_else(|| h.make_error_object(&e));
                            let _ = h.specbind(&var, eobj);
                        }
                        d
                    });
                    let hr = call_function(&parts[1], &[]);
                    with_host(|h| h.unbind_to(depth));
                    return hr;
                }
            }
            Err(e)
        }
    }
}

/// fusevm extension handler. Non-capturing (satisfies `Send`); reaches the heap
/// through the thread-local host.
pub fn ext_dispatch(vm: &mut VM, id: u16, arg: u8) {
    match id {
        ops::TRUTHY => {
            let v = vm.pop();
            vm.push(Value::Bool(el_truthy(&v)));
        }
        ops::CALL => {
            let argc = arg as usize;
            let mut args = Vec::with_capacity(argc);
            for _ in 0..argc {
                args.push(vm.pop());
            }
            args.reverse();
            let symv = vm.pop();
            match call_function(&symv, &args) {
                Ok(v) => vm.push(v),
                Err(e) => abort(vm, e),
            }
        }
        ops::CHECK_ARITY => {
            // Emacs's `eval_sub` resolves the function cell BEFORE it evaluates
            // the argument forms, so `(car (setq x 1) (setq y 2))` signals
            // `(wrong-number-of-arguments car 2)` with x and y still 0. The
            // verdict is taken here rather than at compile time because
            // `fset`/`defalias` can retarget the symbol in between, and Emacs
            // honours the cell that is live at the call.
            let argc = arg as usize;
            let symv = vm.pop();
            let failure = with_host(|h| {
                // An AOP intercept fronts the callee, so the underlying subr's
                // arity is not the arity being called — leave those to `CALL`.
                if !h.intercepts.is_empty() {
                    return None;
                }
                // `eval_sub`: `if (NILP (fun)) xsignal1 (Qvoid_function,
                // original_fun)` — the ORIGINAL symbol, before any argument form
                // runs, even when the cell is an alias chain that dead-ends.
                let kind = h.fn_kind(&symv);
                if matches!(kind, FnKind::Vacant) && is_void_function_head(h, &symv) {
                    let sym = h.intern("void-function");
                    let msg = format!("void-function: {}", h.print(&symv, true));
                    let obj = h.list_from(vec![sym, symv.clone()]);
                    h.set_pending_error(&msg, obj);
                    return Some(msg);
                }
                kind.rejects_before_args(argc)
                    .then(|| h.signal_wrong_nargs(&symv, argc))
            });
            if let Some(e) = failure {
                abort(vm, e);
            }
        }
        ops::GETVAR => {
            let symv = vm.pop();
            match with_host(|h| h.get_value(&symv)) {
                Ok(v) => vm.push(v),
                Err(e) => abort(vm, e),
            }
        }
        ops::SETVAR => {
            let val = vm.pop();
            let symv = vm.pop();
            // The write can fail — `(setq nil 1)` is `setting-constant` — and a
            // discarded error would let the form quietly answer its own value.
            match with_host(|h| h.set_value(&symv, val.clone())) {
                Ok(()) => vm.push(val),
                Err(e) => abort(vm, e),
            }
        }
        ops::DEFVAR_INIT => {
            // `defvar`'s initializer runs only when the variable is void: after
            // `(setq zz 5)`, a later `(defvar zz 9)` leaves zz at 5. `defconst`
            // is the unconditional one and compiles to SETVAR instead. Keywords
            // are self-bound, which is why `(defvar :dv 1)` is a silent no-op
            // rather than `setting-constant`.
            let val = vm.pop();
            let symv = vm.pop();
            let bound = with_host(|h| h.default_boundp_raw(&symv));
            if bound {
                vm.push(val);
            } else {
                match with_host(|h| h.set_value(&symv, val.clone())) {
                    Ok(()) => vm.push(val),
                    Err(e) => abort(vm, e),
                }
            }
        }
        ops::FSET => {
            let def = vm.pop();
            let symv = vm.pop();
            match with_host(|h| h.set_function_value(&symv, def)) {
                Ok(()) => vm.push(symv),
                Err(e) => abort(vm, e),
            }
        }
        ops::SPECBIND => {
            // BIND1: bind into the current (already-open) scope; used by let*.
            let symv = vm.pop();
            let val = vm.pop();
            // `let*` binds each variable as it reaches it, so a constant in the
            // second binding still lets the first init run — which is Emacs's
            // order too.
            match with_host(|h| h.check_settable(&symv)) {
                Ok(()) => with_host(|h| h.bind_value(&symv, val)),
                Err(e) => abort(vm, e),
            }
        }
        ops::SCOPE_OPEN => {
            with_host(|h| h.open_scope());
        }
        ops::MAKE_CLOSURE => {
            let template = vm.pop();
            let clo = with_host(|h| h.instantiate_closure(&template));
            match eval_closure_source(&clo) {
                Ok(()) => vm.push(clo),
                Err(e) => abort(vm, e),
            }
        }
        ops::DBG_LINE => {
            // A DAP statement marker (emitted only in debug mode). The line rides
            // in the chunk's line table for this op; `vm.ip` has already advanced
            // past the marker, so the marker's slot is `ip - 1`. Stack-neutral.
            let line = *vm.chunk.lines.get(vm.ip.saturating_sub(1)).unwrap_or(&0);
            if line != 0 {
                crate::dap::check_line(line);
            }
        }
        _ => {}
    }
}

/// The body of `eval` once its environment is in place. eval.c `eval_sub`
/// interprets a `progn` one subform at a time, expanding each only when it is
/// reached, so a `cl-defstruct`, `defmacro` or `gv-define-setter` earlier in
/// the body is in effect for the forms after it (compiling the whole form
/// first expanded `(setf (S-x p) v)` before S existed). The subforms share one
/// environment, so a value-less `(defvar SYM)` among them reaches the rest.
fn eval_in_place(form: &Value) -> Result<Value, String> {
    let progn_body = with_host(|h| {
        h.list_vec(form)
            .filter(|v| !v.is_empty() && h.sym_name(&v[0]).as_deref() == Some("progn"))
    });
    if let Some(body) = progn_body {
        let mut last = Value::Undef;
        for sub in &body[1..] {
            last = eval_in_place(sub)?;
        }
        return Ok(last);
    }
    // `t` is a self-evaluating constant symbol (its value slot holds itself),
    // represented as `Value::Bool(true)`, which `compile_top` would lower to
    // the integer 1.
    if matches!(form, Value::Bool(true)) {
        return Ok(form.clone());
    }
    let expanded = macroexpand_all_for_eval(form)?;
    let chunk = with_host(|h| crate::compiler::compile_top(h, &expanded))?;
    run_chunk(chunk)
}

/// The printed source of a closure the `eval` walk built, settled when the
/// closure is made — cconv.el `cconv-make-interpreted-closure`, which eval.c
/// `Ffunction` calls with the lambda's body as written:
///
/// - with no lexical variable in scope (or under dynamic binding, where
///   `Ffunction` does not call it at all) the body is kept as written:
///   `(eval '(lambda () (push 1 z)) t)` is `#[nil ((push 1 z)) (t)]`;
/// - otherwise the body becomes its `macroexpand-all`, and an expander's error
///   is signalled here, at closure creation:
///   `(eval '(let ((y 1)) (lambda (x) (when x y))) t)` is
///   `#[(x) ((if x (progn y))) ((y . 1))]`.
///
/// The compiled body is the `eval` walk's in both cases; only the source a
/// closure prints (and compares by, under `equal`) is chosen here.
fn eval_closure_source(clo: &Value) -> Result<(), String> {
    let Some((arglist, raw, has_lexvars)) = with_host(|h| match h.obj(clo) {
        Some(Obj::Closure { src, dynamic, .. }) => {
            let raw = src.raw_body.clone()?;
            Some((
                src.arglist.clone(),
                raw,
                !*dynamic && h.lex.as_ref().is_some_and(|s| s.has_bindings()),
            ))
        }
        _ => None,
    }) else {
        return Ok(());
    };
    let body = if has_lexvars {
        let (form, env) = with_host(|h| {
            let mut lam = vec![h.intern("lambda"), arglist.clone()];
            lam.extend(raw.iter().cloned());
            let lam = h.list_from(lam);
            let function = h.intern("function");
            let env_sym = h.intern("macroexpand-all-environment");
            let env = h.get_value(&env_sym).unwrap_or(Value::Undef);
            (h.list_from(vec![function, lam]), env)
        });
        let expanded = macroexpand_all_builtin(&form, &env)?;
        // `(pcase expanded-form (`#'(lambda ,_args ,_iform . ,newbody) newbody)
        // (_ body))` — Emacs's pattern also binds the interactive form slot,
        // which elisprs keeps inside the body.
        with_host(|h| {
            let lam = h.list_vec(&expanded).and_then(|v| v.get(1).cloned());
            match lam.and_then(|l| h.list_vec(&l)) {
                Some(parts) if parts.len() >= 2 => parts[2..].to_vec(),
                _ => raw.clone(),
            }
        })
    } else {
        raw
    };
    with_host(|h| {
        let new_src = Rc::new(ClosureSrc {
            arglist,
            body: if body.is_empty() {
                vec![Value::Undef]
            } else {
                body
            },
            raw_body: None,
        });
        // cconv-fv runs on the EXPANDED form, so the captures are recomputed
        // from it: `(let ((y 2)) (lambda () (add-to-list 'y 3)))` closes over
        // y only once the compiler macro has turned the call into `(setq y ...)`.
        let new_env = has_lexvars.then(|| h.trim_lex(u32::MAX, &new_src));
        if let Value::Obj(id) = clo {
            if let Some(Obj::Closure { src, env, .. }) = h.arena.get_mut(*id as usize) {
                *src = new_src;
                if let Some(e) = new_env {
                    *env = e;
                }
            }
        }
    });
    Ok(())
}

/// Wide extension handler — for ops with a usize payload (LETBIND/UNBIND counts).
pub fn ext_dispatch_wide(vm: &mut VM, id: u16, n: usize) {
    match id {
        ops::LETBIND => {
            // stack: val1,sym1,...,valn,symn  (symn on top). Inits were evaluated
            // in the outer scope; now open a fresh scope and bind them in parallel.
            let mut pairs = Vec::with_capacity(n);
            for _ in 0..n {
                let sym = vm.pop();
                let val = vm.pop();
                pairs.push((sym, val));
            }
            pairs.reverse();
            // A constant in binding position is rejected here rather than at
            // compile time: the inits have already run, which is Emacs's order,
            // and the signal stays inside any enclosing `condition-case`. No
            // scope is opened on the failing path, so nothing needs unwinding.
            let rejected = with_host(|h| {
                pairs
                    .iter()
                    .find_map(|(sym, _)| h.check_settable(sym).err())
            });
            match rejected {
                Some(e) => abort(vm, e),
                None => with_host(|h| {
                    h.open_scope();
                    for (sym, val) in pairs {
                        h.bind_value(&sym, val);
                    }
                }),
            }
        }
        ops::UNBIND => {
            let _ = n;
            with_host(|h| h.close_scope());
        }
        _ => {}
    }
}

/// Abort the running chunk: record the error and halt the VM immediately (so
/// code after a failing/throwing call does not run). The loop guard
/// `ip < ops.len()` makes this safe.
fn abort(vm: &mut VM, e: String) {
    with_host(|h| h.error = Some(e));
    vm.ip = vm.chunk.ops.len();
}

/// Emacs `most-positive-fixnum` (2^61-1) and `most-negative-fixnum` (-2^61).
/// An integer outside this range is a bignum, even though it still fits an
/// `i64` — matching Emacs, where the two low bits are the type tag.
pub const MOST_POSITIVE_FIXNUM: i64 = 2305843009213693951;
/// See [`MOST_POSITIVE_FIXNUM`].
pub const MOST_NEGATIVE_FIXNUM: i64 = -2305843009213693952;

/// An elisp number in the one place elisp arithmetic has to be exact: an integer
/// is arbitrary-precision, a float is an `f64`. Mixed arithmetic is
/// float-contagious, as in Emacs.
pub enum Num {
    Int(BigInt),
    Float(f64),
}

impl Num {
    pub fn to_f64(&self) -> f64 {
        match self {
            Num::Int(i) => bigint_to_f64(i),
            Num::Float(f) => *f,
        }
    }
}

/// Order two elisp numbers the way Emacs's `arithcompare` (data.c) does: on
/// their *exact* values, never on `f64` images of them.
///
/// The mixed integer/float case is the one that matters. An `f64` has 53 bits of
/// mantissa, so converting a larger integer to compare it rounds — and the
/// rounded image is a *different number*. Measured against `emacs --batch` (GNU
/// Emacs 30.2), with `L` = `(expt 3 34)` = 16677181699666569 (a fixnum:
/// `most-positive-fixnum` is 2^61-1) and `F` = `(float L)` = 16677181699666568.0:
///
/// ```text
/// (= L F) => nil   (< L F) => nil   (> L F) => t
/// (= F L) => nil   (< F L) => t     (> F L) => nil
/// ```
///
/// Emacs answers on the exact values, so the integer is the larger. This is
/// Emacs's own rule, not the JVM languages' (Java/Scala/Groovy promote the
/// integer to `double` and accept the rounded answer) and not Go's (which
/// rejects the mixed pair outright).
///
/// A float is a dyadic rational, so it is exactly comparable to an integer of
/// any size: truncating it loses nothing, and its fractional part breaks a tie
/// on equal integer parts.
///
/// `None` means "incomparable" — a NaN operand, for which every elisp comparison
/// is false and `/=` is true.
pub fn num_cmp(a: &Num, b: &Num) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(y)),
        (Num::Int(x), Num::Float(y)) => cmp_int_f64(x, *y),
        (Num::Float(x), Num::Int(y)) => cmp_int_f64(y, *x).map(std::cmp::Ordering::reverse),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(y),
    }
}

/// Exact ordering of the integer `x` against the float `y`, `None` for a NaN.
/// An infinite `y` is beyond every integer, so it decides on its own.
fn cmp_int_f64(x: &BigInt, y: f64) -> Option<std::cmp::Ordering> {
    use num_traits::FromPrimitive;
    use std::cmp::Ordering;
    if y.is_nan() {
        return None;
    }
    if y == f64::INFINITY {
        return Some(Ordering::Less);
    }
    if y == f64::NEG_INFINITY {
        return Some(Ordering::Greater);
    }
    // `y` is finite, so `from_f64` — which truncates toward zero — is exact and
    // cannot fail.
    let t = y.trunc();
    let ti = BigInt::from_f64(t)?;
    Some(match x.cmp(&ti) {
        // Equal integer parts: the float's fraction decides. `y` above its own
        // truncation means `y` is the larger, so `x` is the smaller.
        Ordering::Equal => t.partial_cmp(&y)?,
        o => o,
    })
}

/// `BigInt` → `f64`, the conversion Emacs does when an integer meets a float.
/// Saturates to ±inf beyond `f64` range, which is what Emacs's `(float (expt 10
/// 400))` yields.
pub fn bigint_to_f64(i: &BigInt) -> f64 {
    use num_traits::ToPrimitive;
    i.to_f64()
        .unwrap_or(if i.sign() == num_bigint::Sign::Minus {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        })
}

/// elisp's numeric semantics, installed into fusevm as a [`fusevm::NumericHook`].
///
/// fusevm's arithmetic ops are awk-flavoured by default — a non-numeric operand
/// coerces (`"a"` → `0.0`) and integer overflow wraps — and the compiler lowers
/// `+`/`-`/`*`/`1+`/`1-` and the numeric comparisons straight to them
/// (`compiler.rs`, `try_native_op`), which is what makes elisp arithmetic
/// JIT-compilable. Strict mode keeps that lowering and hands back only the cases
/// fusevm cannot compute natively:
///
/// - a non-number (string, cons, symbol, `t`, `nil`): Emacs signals
///   `(wrong-type-argument number-or-marker-p X)` — except for a marker, which is
///   its buffer position;
/// - a bignum operand, which rides through the VM as a `Value::Obj` handle;
/// - an integer result that overflowed `i64` *or* left elisp's fixnum range:
///   Emacs's integers are unbounded, so it becomes a bignum.
/// - a *comparison* of an integer with a float where reading the integer as an
///   `f64` would round it (`|int| > 2^53`). fusevm answers such a pair natively
///   up to and including 0.17.0 — on the rounded images, which is the wrong
///   answer for elisp — and delegates it from the release after 0.17.0, because
///   only the host knows its language's rule. Emacs's rule is exact comparison
///   (see [`num_cmp`]), so this hook answers on exact values.
///
/// Everything else — fixnum arithmetic in range, all float arithmetic, and every
/// comparison an `f64` can represent without rounding — never reaches here and
/// stays on the VM's (and the JIT's) fast path. The compiler only ever lowers
/// `+`/`-`/`*`/`1+`/`1-`/`(- X)` and the six comparisons to VM ops
/// (`compiler.rs`, `try_native_op`), so `Div`, `Pow` and `Mod` do not arrive
/// from compiled elisp at all.
pub(crate) fn numeric_hook(op: NumOp, a: &Value, b: &Value) -> Result<Value, String> {
    with_host(|h| {
        // `(+ 1 (point-marker))` — a marker is a number in arithmetic position.
        let coerce = |h: &ElispHost, v: &Value| -> Option<Num> {
            match v {
                Value::Int(n) => Some(Num::Int(BigInt::from(*n))),
                Value::Float(f) => Some(Num::Float(*f)),
                Value::Obj(_) => match h.obj(v) {
                    Some(Obj::Bignum(b)) => Some(Num::Int(b.clone())),
                    _ => h.marker_position(v).map(|p| Num::Int(BigInt::from(p))),
                },
                _ => None,
            }
        };
        let unary = matches!(op, NumOp::Neg);
        let an = coerce(h, a).ok_or_else(|| h.signal_wrong_type("number-or-marker-p", a))?;
        let bn = if unary {
            Num::Int(BigInt::from(0))
        } else {
            coerce(h, b).ok_or_else(|| h.signal_wrong_type("number-or-marker-p", b))?
        };
        h.apply_num_op(op, an, bn)
    })
}

/// Install the elisp execution contract on a VM: the extension dispatchers, the
/// strict numeric hook, the fixnum range and the tracing JIT.
///
/// `VM::reset` preserves every one of these, so a pooled VM is configured once
/// and reused.
fn configure_vm(vm: &mut VM) {
    vm.set_extension_handler(Box::new(ext_dispatch));
    vm.set_extension_wide_handler(Box::new(ext_dispatch_wide));
    // elisp is not awk: arithmetic signals on a non-number and promotes past
    // fixnum range instead of coercing and wrapping. The hook is what the VM
    // (and its JIT) call for the cases they cannot compute natively.
    vm.set_numeric_hook(std::sync::Arc::new(numeric_hook));
    vm.set_fixnum_range(MOST_NEGATIVE_FIXNUM, MOST_POSITIVE_FIXNUM);
    // Hot loops trace-compile through fusevm's Cranelift JIT; with the
    // `jit-disk-cache` feature, compiled native code is persisted across runs.
    // Under the DAP debugger the JIT is disabled so every `DBG_LINE` statement
    // marker fires through the interpreter (a JIT-compiled trace would elide the
    // extension-op callback and the debugger could never pause).
    if !debug_mode() {
        vm.enable_tracing_jit();
    }
}

/// Read a finished VM's outcome as an elisp result.
fn vm_outcome(vm: &VM, outcome: VMResult) -> Result<Value, String> {
    if let Some(e) = with_host(|h| h.take_error()) {
        return Err(run_signal_handlers(e));
    }
    match outcome {
        VMResult::Ok(v) => Ok(v),
        VMResult::Halted => Ok(vm.stack.last().cloned().unwrap_or(Value::Undef)),
        VMResult::Error(e) => Err(run_signal_handlers(e)),
    }
}

/// Run a compiled chunk on a fresh fusevm VM, returning the elisp result.
///
/// Top-level entry point (one call per file / `eval` form). A CLOSURE body goes
/// through [`run_body`] instead, which pools its VM.
pub fn run_chunk(chunk: Chunk) -> Result<Value, String> {
    with_host(|h| h.error = None);
    let mut vm = VM::new(chunk);
    configure_vm(&mut vm);
    let outcome = vm.run();
    vm_outcome(&vm, outcome)
}

/// A closure body's pooled VMs, plus the `Rc` that owns the chunk they hold.
///
/// Keeping the `Rc` alive is what makes the key sound: the key is the `Rc`'s
/// address, and an address can only be handed to a second chunk after the first
/// is freed.
struct VmPoolEntry {
    _chunk: Rc<Chunk>,
    /// Boxed so the pooled VM never travels through a stack frame. A `VM` is a
    /// large struct (stack, frames, globals, JIT state), and elisp call frames
    /// nest one native frame per Lisp frame — holding an unboxed one on the
    /// frame alongside the live one cost enough stack to overflow a 2 MiB test
    /// thread (`cargo test --test eval` aborted with "has overflowed its
    /// stack"). `clippy::vec_box` reads the `Box` as redundant indirection,
    /// which it would be if the element never left the `Vec`; here it is what
    /// keeps the element off the call frame.
    #[allow(clippy::vec_box)]
    vms: Vec<Box<VM>>,
}

thread_local! {
    /// Pooled VMs keyed by closure body.
    ///
    /// `VM::new` allocates a JIT compiler, a 256-value stack, a frame vector and
    /// a globals vector, and the caller used to hand it a fresh DEEP COPY of the
    /// body `Chunk` — `ops`, `constants`, `lines`, and one `String` per entry in
    /// `names` — on EVERY elisp call. Profiling a 200 000-call loop
    /// (`sample`, macOS, debug build) put `_platform_memmove` at 141 of the
    /// interpreter thread's 978 samples, second only to `VM::exec_op` at 177.
    ///
    /// Keying by chunk is what removes the copy: a pooled VM already holds the
    /// chunk it ran last time, so [`run_body`] takes it back OUT of the VM
    /// (`std::mem::take`) and hands the same value to `VM::reset`. Nothing is
    /// cloned on a warm call, and the VM's JIT state — traces compiled for that
    /// exact chunk — survives with it.
    #[allow(clippy::type_complexity)]
    static VM_POOL: RefCell<HashMap<usize, VmPoolEntry, BuildPtrHasher>> =
        RefCell::new(HashMap::default());
}

/// A hasher for keys that are already well-distributed machine words (here, a
/// chunk's address). `HashMap`'s default SipHash is built to resist adversarial
/// keys, which a pointer this map never sees; on the call path it was pure
/// overhead. This is Fibonacci hashing — one multiply, no state.
#[derive(Default, Clone, Copy)]
pub struct PtrHasher(u64);

impl std::hash::Hasher for PtrHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(u64::from(*b));
        }
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type BuildPtrHasher = std::hash::BuildHasherDefault<PtrHasher>;

/// Most VMs kept per chunk. Recursion needs one live VM per frame; past this
/// depth the extra VMs are dropped rather than held for the process's lifetime.
const VM_POOL_PER_CHUNK: usize = 16;

/// Run a closure body, reusing a pooled VM for that exact body when one is free.
///
/// Re-entrant: a recursive call finds the pool empty and builds its own VM, so
/// the pool holds at most one VM per live frame of that body.
pub fn run_body(body: &Rc<Chunk>) -> Result<Value, String> {
    with_host(|h| h.error = None);
    let key = Rc::as_ptr(body) as usize;
    let pooled = VM_POOL.with(|p| p.borrow_mut().get_mut(&key).and_then(|e| e.vms.pop()));
    let mut vm: Box<VM> = match pooled {
        Some(mut vm) => {
            // The VM already holds this chunk: move it out and straight back in,
            // so `reset` clears the run state without copying the program.
            let chunk = std::mem::take(&mut vm.chunk);
            vm.reset(chunk);
            vm
        }
        None => {
            let mut vm = Box::new(VM::new((**body).clone()));
            configure_vm(&mut vm);
            vm
        }
    };
    let outcome = vm.run();
    let result = vm_outcome(&vm, outcome);
    VM_POOL.with(|p| {
        let mut pool = p.borrow_mut();
        let entry = pool.entry(key).or_insert_with(|| VmPoolEntry {
            _chunk: Rc::clone(body),
            vms: Vec::new(),
        });
        if entry.vms.len() < VM_POOL_PER_CHUNK {
            entry.vms.push(vm);
        }
    });
    result
}

/// Drop every pooled VM. Called from `reset_host`: the pooled VMs hold chunks
/// whose constants are arena handles into the host being replaced.
pub fn clear_vm_pool() {
    VM_POOL.with(|p| p.borrow_mut().clear());
}

#[cfg(test)]
mod numeric_hook_tests {
    use super::*;

    /// `(expt 3 34)`: a fixnum (`most-positive-fixnum` is 2^61-1) far enough past
    /// 2^53 that its `f64` image is a *different* integer.
    const L: i64 = 16_677_181_699_666_569;
    /// `(float (expt 3 34))` — one less than `L`.
    const F: f64 = 16_677_181_699_666_568.0;

    fn hook(op: NumOp, a: Value, b: Value) -> Value {
        reset_host();
        numeric_hook(op, &a, &b).expect("numeric hook")
    }

    fn truthy(v: &Value) -> bool {
        matches!(v, Value::Bool(true))
    }

    /// The rounding the whole fix is about: `L` and `F` are different numbers
    /// that share an `f64` image, so any comparison routed through `f64` must
    /// call them equal.
    #[test]
    fn the_f64_image_of_l_is_not_l() {
        assert_eq!(L as f64, F);
        assert_ne!(L, F as i64);
        assert_eq!(F as i64, L - 1);
    }

    /// The hook compares a mixed integer/float pair on exact values, in both
    /// operand orders. Ground truth (`emacs --batch`, GNU Emacs 30.2), with
    /// `L` = `(expt 3 34)` and `F` = `(float L)`:
    ///
    /// ```text
    /// (=  L F) => nil   (/= L F) => t     (<  L F) => nil
    /// (>  L F) => t     (<= L F) => nil   (>= L F) => t
    /// (=  F L) => nil   (/= F L) => t     (<  F L) => t
    /// (>  F L) => nil   (<= F L) => t     (>= F L) => nil
    /// ```
    ///
    /// fusevm answers this pair natively through 0.17.0 — on the rounded images,
    /// so `=` came out `t` — and delegates it here from the next release, which
    /// is why the hook is exercised directly rather than through `run_chunk`.
    #[test]
    fn hook_compares_int_against_float_exactly() {
        // Integer first: L is the larger.
        for (op, want) in [
            (NumOp::Eq, false),
            (NumOp::Ne, true),
            (NumOp::Lt, false),
            (NumOp::Gt, true),
            (NumOp::Le, false),
            (NumOp::Ge, true),
        ] {
            let got = hook(op, Value::Int(L), Value::Float(F));
            assert_eq!(truthy(&got), want, "({op:?} L F) => {got:?}");
        }
        // Float first: the mirrored answers.
        for (op, want) in [
            (NumOp::Eq, false),
            (NumOp::Ne, true),
            (NumOp::Lt, true),
            (NumOp::Gt, false),
            (NumOp::Le, true),
            (NumOp::Ge, false),
        ] {
            let got = hook(op, Value::Float(F), Value::Int(L));
            assert_eq!(truthy(&got), want, "({op:?} F L) => {got:?}");
        }
    }

    /// Exactness must not cost the ordinary answers: a float that *is* the
    /// integer still compares equal, and a fractional float still orders.
    /// Ground truth: `(= 1 1.0)` => t, `(< 1 1.5)` => t, `(> 2 1.5)` => t,
    /// `(= 0 -0.0)` => t, `(= (expt 2 53) (float (expt 2 53)))` => t,
    /// `(> (1+ (expt 2 53)) (float (expt 2 53)))` => t.
    #[test]
    fn hook_keeps_the_representable_answers() {
        assert!(truthy(&hook(NumOp::Eq, Value::Int(1), Value::Float(1.0))));
        assert!(truthy(&hook(NumOp::Lt, Value::Int(1), Value::Float(1.5))));
        assert!(truthy(&hook(NumOp::Gt, Value::Int(2), Value::Float(1.5))));
        assert!(truthy(&hook(NumOp::Eq, Value::Int(0), Value::Float(-0.0))));
        let two53 = 1i64 << 53;
        let two53f = two53 as f64;
        assert!(truthy(&hook(
            NumOp::Eq,
            Value::Int(two53),
            Value::Float(two53f)
        )));
        assert!(truthy(&hook(
            NumOp::Gt,
            Value::Int(two53 + 1),
            Value::Float(two53f)
        )));
    }

    /// An infinity is beyond every integer and a NaN is incomparable, both ways
    /// round. Ground truth: `(< L 1.0e+INF)` => t, `(> L -1.0e+INF)` => t,
    /// and against `0.0e+NaN` every comparison is nil while `/=` is t.
    #[test]
    fn hook_handles_infinities_and_nan() {
        assert!(truthy(&hook(
            NumOp::Lt,
            Value::Int(L),
            Value::Float(f64::INFINITY)
        )));
        assert!(truthy(&hook(
            NumOp::Gt,
            Value::Int(L),
            Value::Float(f64::NEG_INFINITY)
        )));
        for op in [NumOp::Eq, NumOp::Lt, NumOp::Gt, NumOp::Le, NumOp::Ge] {
            assert!(!truthy(&hook(op, Value::Int(L), Value::Float(f64::NAN))));
            assert!(!truthy(&hook(op, Value::Float(f64::NAN), Value::Int(L))));
        }
        assert!(truthy(&hook(
            NumOp::Ne,
            Value::Int(L),
            Value::Float(f64::NAN)
        )));
    }

    /// Arithmetic is *not* exact and must not become so: Emacs is
    /// float-contagious, so a mixed pair rounds the integer to `f64` first.
    /// Ground truth: `(+ L 0.0)` => 16677181699666568.0, `(* L 2.0)` =>
    /// 33354363399333136.0, `(- 0.0 L)` => -16677181699666568.0.
    #[test]
    fn hook_arithmetic_stays_float_contagious() {
        assert_eq!(
            hook(NumOp::Add, Value::Int(L), Value::Float(0.0)),
            Value::Float(16_677_181_699_666_568.0)
        );
        assert_eq!(
            hook(NumOp::Mul, Value::Int(L), Value::Float(2.0)),
            Value::Float(33_354_363_399_333_136.0)
        );
        assert_eq!(
            hook(NumOp::Sub, Value::Float(0.0), Value::Int(L)),
            Value::Float(-16_677_181_699_666_568.0)
        );
    }

    /// A bignum rides through the VM as a heap handle, so the hook sees it as
    /// `Value::Obj` — and must compare it against a float just as exactly.
    /// Ground truth, with `B` = `(expt 3 100)`: `(= B (float B))` => nil,
    /// `(> B (float B))` => t, `(< (float B) B)` => t.
    #[test]
    fn hook_compares_bignum_against_float_exactly() {
        use num_traits::One;
        reset_host();
        let (big, bigf) = with_host(|h| {
            let mut n = BigInt::one();
            for _ in 0..100 {
                n *= 3;
            }
            let f = bigint_to_f64(&n);
            (h.make_integer(n), f)
        });
        assert!(matches!(big, Value::Obj(_)), "expected a heap bignum");
        assert!(!truthy(
            &numeric_hook(NumOp::Eq, &big, &Value::Float(bigf)).unwrap()
        ));
        assert!(truthy(
            &numeric_hook(NumOp::Gt, &big, &Value::Float(bigf)).unwrap()
        ));
        assert!(truthy(
            &numeric_hook(NumOp::Lt, &Value::Float(bigf), &big).unwrap()
        ));
    }
}

#[cfg(test)]
mod arity_table_tests {
    use super::*;

    /// `signal_closure_wrong_nargs` binary-searches the table, so an entry out of
    /// byte order is silently never found.
    #[test]
    fn prelude_c_subr_names_are_sorted_and_unique() {
        assert!(PRELUDE_C_SUBR_NAMES.windows(2).all(|w| w[0] < w[1]));
    }
}
