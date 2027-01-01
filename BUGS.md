# elisprs — known parity bugs vs Emacs Lisp

Goal: behavioral parity with real Emacs Lisp. Each entry below is a **reproduced
divergence** between `elisp -e EXPR` and `emacs -Q --batch --eval '(prin1 EXPR)'`,
checked against **GNU Emacs 30.2**.

Repro helpers:

```sh
E=./target/debug/elisp
elref() { emacs -Q --batch --eval "(prin1 $1)" 2>&1; }   # ground truth
```

---

## Differential fuzzing vs Emacs 30.2 — ✅ FIXED

`scripts/fuzz_parity.sh` generates a seeded corpus of random elisp forms and runs
every one under both `emacs -Q --batch` (ground truth) and `elisp`, comparing the
value *and* the signalled error. It reduced a 2,000-form corpus from 334 diverging
forms to 119, and the residue is error-data shape in corners (a closure's printed
form inside `wrong-number-of-arguments`, `invalid-function` data, `args-out-of-range`
on some `seq-*` paths). What it found and what was fixed:

- **Integer overflow wrapped instead of promoting.** Emacs's integers are
  unbounded; `(expt 2 70)` answered `0`, `(* 1000000000000 1000000000000)` wrapped.
  elisprs now has bignums (`Obj::Bignum`), and integers promote everywhere: the
  arithmetic ops, `expt`/`ash`/`lsh`/`abs`/bitwise, `/` `%` `mod`, rounding, the
  reader (a literal too big for an `i64` silently became a *float*), the printer,
  `eq`/`eql`/`equal`, `sxhash`, `format`, `number-to-string`, `string-to-number`.
- **Arithmetic coerced non-numbers.** `(+ 1 "a")` answered `1.0` and
  `(min "str" 1)` answered `"str"` — fusevm's ops are awk-flavoured, and the
  compiler lowers elisp's `+`/`-`/`*`/comparisons straight to them. fusevm 0.14.6
  added a numeric hook so those ops delegate the cases they cannot compute; elisp
  now signals `(wrong-type-argument number-or-marker-p "a")`.
- **`(eval 2.5 t)` answered `2` the second time.** fusevm's block JIT returned its
  result register as `Value::Int` unconditionally, truncating any float chunk
  result once the cache was warm.
- **A warm script cache shadowed the `exp` builtin.** The heap image re-interned
  uninterned symbols; the prelude binds a local named `exp`. Cold run: `0.367…`.
  Warm run: `void-function exp`.
- **Comparison was lossy** above 2^53 (`=` compared `f64`s).
- **Float printing** did not follow Emacs's shortest-round-trip `%g`.
- **Error data** leaked raw heap handles (`(obj:154357)`), omitted the offending
  value, and used one predicate where Emacs uses four (`numberp` /
  `number-or-marker-p` / `integerp` / `integer-or-marker-p`).
- **Regexp errors** leaked `fancy-regex`'s parser text; Emacs's own messages and
  tolerances (`"*x"`, `[z-a]`) are reproduced now.
- `match-data` trailing unmatched groups, `print-escape-control-characters`,
  `seq-union` dedup, and the `string-suffix-p` / `nconc` / `string-to-vector` /
  `concat` / `remq` / `delq` / `string=` tolerances.

A second pass over the same corpus took it from 119 to 56 diverging forms and
found two more semantic bugs (not just error shapes):

- **`(eval FORM t)` evaluated FORM in the caller's lexical scope.**
  `(let ((x 5)) (eval 'x t))` returned 5; Emacs signals `(void-variable x)`. Any
  closure FORM created also captured — and printed — the caller's bindings.
- **A closure printed as `#<closure>`** rather than as its source
  (`#[(x) ((list x x)) (t)]`), which also made every `wrong-number-of-arguments`
  involving a closure or subr diverge.

Plus: argument checking order (`(max t 'foo)` names `t`), `seq-subseq` bounds,
`split-string` with an empty separator, `ash` with a bignum count, and the
`capitalize` / `sort` / `mapcar` / `format` / `intern` / `last` / `plist-get` type
contracts.

A third pass took the same corpus from 56 to 46 diverging forms, and found the
worst bug yet — one that has nothing to do with Emacs parity per se:

- **A handled error poisoned the identity of the next one.** The error message and
  the structured error object travel on separate channels and were never paired, so
  an object left behind by an already-caught error was picked up by the next error
  that only produced a message. `(condition-case e (progn (ignore-errors (error
  "boom")) (car 1)) (error e))` answered `(error "boom")` — the wrong condition
  entirely, which any `condition-case` dispatching on the symbol would then
  mis-handle.
- **A speculative function lookup left an error behind**: `macroexpand-1` probes a
  form's head to see whether it names a macro, and a failed probe registered an
  `invalid-function` object that then replaced the real error.

Plus: `min`/`max` as subrs, improper lists naming their tail, `substring` index
types, `seq-take`/`seq-drop` argument checks.

A fourth pass (three fresh 3,000-form corpora, seeds 20260716 / 424242 / 987654)
cleared the numeric/format/symbol-identity cluster:

- **`%d` erred on non-finite floats.** Emacs renders the word:
  `(format "%d%%" 0.0e+NaN)` → `"nan%"`, `(format "%+d" 1.0e+INF)` → `"+inf"` —
  space-padded to width (the `0` flag is ignored), the sign flags applying to
  infinities but never to NaN. `%o`/`%x`/`%X` instead signal `(overflow-error)`,
  and `%c` rejects any float (even integral) as a type mismatch.
- **`fround`/`ffloor`/`fceiling`/`ftruncate` accepted any number.** They are
  `CHECK_FLOAT` subrs: `(fround 0)` is `(wrong-type-argument floatp 0)`, and the
  error names the offender (`floatp`, not `numberp`).
- **`make-symbol`/`intern-soft` dropped the offender** from their `stringp` error
  data: `(make-symbol 1.5)` said `(wrong-type-argument stringp)` with no datum.
- **`(symbolp (= 1 2))` answered nil.** A computed nil traveled as a raw boolean
  that `symbolp` didn't recognize as the symbol nil.
- **Number-lookalike symbol names printed unescaped.** `(intern "0.0e+NaN")`
  printed `0.0e+NaN` (which reads back as a float); the printer's numeric-token
  check missed the non-finite float syntax, bignum-sized integers, and `1.`.
- **Error-object identity of the predicate pool.** `natnump`/`nlistp` were
  prelude lambdas, so `(sort '(…) #'natnump)` reported a closure where Emacs
  says `#<subr natnump>` — both are C subrs now. `not` was its own subr where
  Emacs has `(defalias 'not #'null)`, so `#'not` misprinted as `#<subr not>`.
  Byte-compiled `cl-evenp`/`cl-oddp` report a wrong argument count as
  exec_byte_code's `((MANDATORY . NONREST) NARGS)` cons — `(1 . 1)`, never a
  printed closure. `substring-no-properties` likewise became the C subr it is
  in Emacs (with its `stringp`-before-indices check).
- **Text-property fns validated OBJECT with `bufferp`.** Emacs uses
  `buffer-or-string-p` (`(get-text-property 1 't 97)`), and one `propertize`
  call covering a range is ONE printed interval — per-char plists sharing an
  object no longer split into `0 1 … 1 2 …` runs even when a plist key is a
  string (which the structural merge couldn't compare).
- **`(- -0.0)`** is float negation → `0.0` (verified already correct; pinned by
  a regression test alongside `(+ -0.0)` / `(- -0.0 0)` staying `-0.0`).

Reproduce any of it:

```sh
bash scripts/fuzz_parity.sh -n 2000 -s 1      # seeded: same corpus every run
bash scripts/fuzz_parity.sh -c corpus.el      # re-check a saved corpus
```

A fourth pass (three 3,000-form seeded corpora) targeted the string functions,
and its through-line was that **Emacs defines most of them in Lisp, and the Lisp
definition — check order included — is the contract**:

- **`replace-regexp-in-string` is now the subr.el Lisp definition** (ported into
  the prelude, replacing a Rust reimplementation). That one move fixed five
  distinct gaps: `(length string)` rejects a non-sequence first (`sequencep 97`,
  not `stringp 97`), a nil STRING flows to `(substring nil 0 0)` (`arrayp nil` —
  even when the regexp is invalid, since l = 0 never compiles it), REGEXP is
  type-checked by `string-match` only when the loop runs (`stringp sym`), REP is
  not examined until a match happens (`(replace-regexp-in-string "123" [1 2]
  "line\nbreak")` returns the string), and `(< start l)` stops the empty-regexp
  loop from appending one more replacement at end-of-string
  (`(replace-regexp-in-string "" "t" "-4.5")` => `"t-t4t.t5"`, no trailing `t`).
- **`string-prefix-p` / `string-suffix-p` / `string-remove-prefix` /
  `string-remove-suffix`** now length-test exactly like subr.el / subr-x.el:
  both `length`s come before any string check (so `(string-prefix-p 97 "ab")` is
  `sequencep 97` and `(string-suffix-p 97 0)` names `0`, the STRING, whose
  length is taken first), a too-long prefix answers nil even for a non-string
  STRING (`(string-prefix-p "hello world" [1 2])` => nil, and
  `(string-remove-prefix "Hello, World" nil)` => nil), and only then does
  `compare-strings` signal `stringp`.
- **`string-join` is `mapconcat`**, whose up-front `length` names an improper
  list's tail: `(string-join (cons '- 9) 1.5)` => `(wrong-type-argument listp 9)`.
- **`string-empty-p` is `(string= STRING "")`** — `(string-empty-p nil)` is nil
  (symbol name), not a `stringp` error; `string-equal-ignore-case` is
  `compare-strings` and takes ONLY strings (`(string-equal-ignore-case nil "x")`
  signals `stringp nil`); `string-lessp` accepts a string or symbol and checks
  its first argument first (`(string< 97 "aa")` => `stringp 97`, and vectors are
  rejected, not silently compared).
- **`case-fold-search` reaches everything `string-match` reaches**:
  `split-string` compiled its separator case-sensitively
  (`(split-string "HELLO" "hello")` => `("" "")` in batch Emacs), and a
  backreference under folding must match cross-case
  (`(string-trim "aAbB" "\\(a\\)\\1" "a+")` => `"bB"` — fancy-regex 0.14
  compared backrefs case-sensitively under `(?i)`; 0.16 is the new floor).
- **`upcase`/`downcase`/`capitalize` on a character**: a negative integer is not
  a character (`char-or-string-p -1`), but one above the character range comes
  back unchanged (`(upcase 4194304)` => `4194304` — Emacs treats high bits as
  event modifiers). `upcase-initials` treated only ASCII as word constituents,
  leaving `"αβγ"` untouched; word chars are digits or cased letters, so it is
  `"Αβγ"`.
- **Check order elsewhere**: `substring` checks the array before the indices
  (`(substring -1 1.5)` => `arrayp -1`), `substring-no-properties` insists on a
  string (`stringp 97`, not `arrayp`), `split-string` type-checks its separator
  regexp before the string (`(split-string [1 2] 97)` => `stringp 97`).
- **GNU regex's two `\{` diagnostics**: content that can never appear in an
  interval is `Invalid content of \{\}` even when the pattern then ends
  (`"a\{x"`, `"a\{2\)"`), while running out of pattern with the interval still
  well-formed is `Unmatched \{` (`"a\{2,"`). An empty interval is valid:
  `(string-match "a\\{\\}" "b")` => 0.

The same pass's list/sequence cluster — and one **process-killing crash**:

- **`assoc-string` with a nil key spun forever.** A matched element may itself
  be nil (`(assoc-string nil '(… nil))`: key nil and element nil both compare
  as `"nil"` via `symbol-name`), and the walk looped on "result still nil",
  never advancing — 100% CPU, unbounded allocation, dead process (fuzz form
  #2745, seed 424242). The walk now carries a DONE flag like C `Fassoc_string`.
- **`nconc` is Fnconc, not an append-alike.** Every argument but the last must
  be a *cons* — `(nconc 0 '(1))` is `(wrong-type-argument consp 0)`, not
  `listp` — and each argument's spine is walked to its LAST CONS, so a dotted
  tail is overwritten, never an error: `(nconc '(1) '(2 . 3) '(4))` => `(1 2 4)`.
  `mapcan` is mapcar + `nconc` (it used `append`), so dotted per-element
  results splice: `(mapcan (lambda (x) (cons x x)) (list -0.0 t))` =>
  `(-0.0 t . t)`.
- **`mapconcat` mapped and concatenated incrementally.** Fmapconcat length-checks
  SEQ first (dotted SEQ names its tail), runs FUNCTION over *every* element,
  and only then concatenates — `(mapconcat #'zerop (vector 0 'nil))` fails
  inside `zerop` on the second element, never on concatenating the first `t`.
  `concat` itself now enforces Fconcat's contract: an argument is a string,
  nil, or a list/vector of *characters*; a list argument's structure is checked
  before its elements (`(concat '(a . 2))` => `listp 2`, `(concat '(a a))` =>
  `characterp a`); elisprs silently skipped non-characters, so
  `(mapconcat (lambda (x) (list x x)) (vector 'car t 1000) "z")` answered
  `"zzϨϨ"`. `vconcat` shares the list walk (`(vconcat '(t . 9))` => `listp 9`).
- **`cl-sort` rejected strings and mis-named its error.** cl-seq.el coerces any
  non-list with `(append SEQ nil)` — whose failure is `sequencep`, not bare
  `sort`'s `list-or-vector-p` — sorts a string via vconcat/concat round-trip,
  and writes a vector's sorted elements back in place (`:key` honored).
- **Which end of an improper list an error names.** `assq`/`assoc`/`rassoc`/
  `alist-get`, and `nth`/`nthcdr` mid-walk, are `CHECK_LIST_END`: they name the
  WHOLE list (`(assq 'a (cons -1 10))` => `listp (-1 . 10)`); `nth`'s *final*
  `car` names the tail value (`(nth 1 '(1 . 2))` => `listp 2`); `nreverse`
  relinks first and signals after, so it names the now-mutated head cons
  (`(nreverse (cons "p" 32))` => `listp ("p")`); `delete-dups` sizes with
  `length` first (`sequencep sym` / `listp 2.5`).
- **seq.el/subr.el guards were missing.** `seq-partition` with N < 1 is nil
  without touching SEQ — elisprs looped forever on zero progress
  (`(seq-partition "ab" 0)` hung). `butlast` with N ≤ 0 returns LIST
  unvalidated (`(butlast 0 0)` => `0`). `seq-drop` on a list is `(nthcdr n
  list)` (`integerp` on a bad N) while other sequences hit the generic
  `(<= n 0)` (`number-or-marker-p`); `seq-subseq` defers strings/vectors to
  `substring` (`integerp`, `args-out-of-range`) and keeps seq.el's plain
  `error` for list indices. `rassq-delete-all`/`assq-delete-all` are the
  destructive subr.el loops, whose `(car alist)` names a non-list with `listp`.
- **`aref` dispatches on the array's type before any bounds check** —
  `(aref 97 -7)` is `(wrong-type-argument arrayp 97)`, not `args-out-of-range`.

A fifth pass (fresh 3,000-form corpus, seed 555001) cleared the plist /
delete-family / sort-order cluster — its through-line is that the C walks'
exact break points and CHECK_LIST_END data are the contract:

- **`plist-get` never signals.** Fplist_get walks with `FOR_EACH_TAIL_SAFE`
  and breaks on a non-cons cdr BEFORE testing the key: `(plist-get '(1 . 2) 1)`,
  `(plist-get '(1) 1)`, `(plist-get 5 1)` are all nil (elisprs signalled
  `listp` on the dotted cdr). `plist-member` tests the key FIRST — so
  `(plist-member '(1 . 2) 1)` => `(1 . 2)` — but ends with CHECK_TYPE naming
  the WHOLE plist under `plistp` (`(plist-member '(1 2 . 3) 99)` =>
  `plistp (1 2 . 3)`, and a non-list is `plistp`, never `listp`). `plist-put`
  breaks BEFORE its key test, so `(plist-put '(1 . 2) 1 9)` and
  `(plist-put '(1) 1 9)` are `plistp` errors even though the key is present.
- **Empty strings are `eq`.** Emacs keeps ONE shared `empty_unibyte_string`
  object (alloc.c), so every 0-length construction — `""`, `(make-string 0 C)`,
  `(substring s 0 0)`, `(copy-sequence "")` — is the same object, and
  plist-put's default `eq` test REPLACES under an equal-but-differently-written
  `""` key: `(plist-put '("" -65536) "" V)` => `("" V)`, where elisprs
  appended a second pair.
- **`delq`/`delete` error data is the list AFTER head removals.** Fdelq/Fdelete
  rebind LIST past deleted head cells before `CHECK_LIST_END`, so
  `(delq 'a (cons 'a 5))` => `listp 5` while `(delq 'x (cons 'a 5))` names the
  whole `(a . 5)`. `delete` on a dotted list SIGNALED nothing at all in elisprs
  (`(delete "str" '("a" . [1 2]))` returned the list); it now walks like Fdelete
  and filters vectors/strings into fresh copies (`(delete ?a "abca")` =>
  `"bc"`, previously a char list). `remq` is subr.el's: cdr past head matches,
  then `memq` (names the WHOLE list) and only on a hit
  `(delq ELT (copy-sequence LIST))` (names the TAIL) — so
  `(remq "x" '("αβγ" . N))` => `listp ("αβγ" . N)` but `(remq 'a '(x a . 3))`
  => `listp 3`. `remove` is delete-over-copy-sequence, and a non-sequence is
  `sequencep` through `delete`/`remove` but `listp` through `delq`/`remq`.
- **`sort`'s comparison ORDER is tim_sort's.** Emacs 30 sorts with src/sort.c
  (the CPython listsort port); under MAX_MINRUN (64) that is exactly count_run
  + binary insertion, whose FIRST predicate call is `pred(a[1], a[0])` — a
  throwing predicate therefore names a[1]: `(cl-sort '(t 1.0 nil)
  #'string-to-number)` => `stringp 1.0` (elisprs's merge sort first compared
  the nil). The host sort now reproduces count_run + binarysort verbatim below
  64 elements, logging-predicate-identical to Emacs.
- **`zerop` is not a subr.** It is a byte-compiled defsubst from subr.el
  (`(subrp (symbol-function 'zerop))` => nil), so a wrong argument count is
  exec_byte_code's `((MANDATORY . NONREST) NARGS)`: `(seq-reduce #'zerop "ab"
  0)` => `(wrong-number-of-arguments (1 . 1) 2)`, never `#<subr zerop>`. The
  Rust subr is gone; the prelude defines it (which also survives the
  bytecode-cache heap image, where a shadowing defun over a registered subr
  was silently lost on cache HIT).
- **`string-trim` trims the RIGHT side first** — subr-x's
  `(string-trim-left (string-trim-right S TRIM-RIGHT) TRIM-LEFT)` — so with two
  bad regexps the right one's compile error wins:
  `(string-trim "" "\\(" "[")` => `(invalid-regexp "Unmatched [ or [^")`.
- **`apply`'s improper spread names the TAIL.** Fapply sizes SPREAD with
  `list_length`, whose CHECK_LIST_END names the loop variable:
  `(apply #'1- (cons 2.5 -2))` => `listp -2` (elisprs named the whole cons).
- **`cl-remove-if` with a nil predicate removes nils.** cl-seq.el routes
  through `(cl-remove nil SEQ :if PRED …)` and a nil `:if` falls back to
  cl--check-test's item-`eql` matching — `(cl-remove-if nil '(nil 2 nil))` =>
  `(2)`, `(cl-remove-if nil '(2 +))` => `(2 +)` (elisprs funcalled nil). The
  NOT is dropped in the fallback, so `cl-remove-if-not` removes nils too.

Still open from this corpus: interpreted closures capture (and print) the whole
enclosing lexical environment where Emacs 30's cconv captures only free
variables — `(let ((x 1.5e300)) (sort '(42 t) (lambda (x) (cons x x))))` errors
naming `#[(x) ((cons x x)) ((x . 1.5e+300))]` where Emacs prints
`#[(x) ((cons x x)) (t)]`.

---

## Additional parity gaps found via sweep — ✅ FIXED

Beyond the numbered entries below, fresh `elisp` vs `emacs -Q` sweeps surfaced
and fixed: `vconcat`, `string-to-vector`, `logcount`, `string-equal-ignore-case`,
`upcase-initials`, `most-positive-fixnum` / `most-negative-fixnum`; `abs` keeping
int/float type and normalizing `-0.0`; `string-prefix-p` / `string-suffix-p`
IGNORE-CASE; `assoc` TESTFN; `string-pad` PADDING/START. Introspection: added
`symbol-function`, `intern-soft`, `subrp`, `macrop`, `special-form-p`,
`char-uppercase-p`, `string-distance`, `fixnump`, `bignump` (with `macrop` /
`special-form-p` matching Emacs's classification). Sequences: `seq-concatenate`,
`copy-alist`, `substring-no-properties`; `alist-get` DEFAULT/TESTFN; `string-trim`
regexp arguments. Format: `+`/space sign flags and C-style `%e`; added
`hash-table-test`, `nbutlast`, `memql`, `assoc-string`; `string-search` START arg.
`format` `%x`/`%o` sign+magnitude for negatives and `#` flag. `case-fold-search`
(default t) honored by `string-match`/`replace-regexp-in-string`; `incf`/`decf`/
`cl-incf`/`cl-decf` on generalized places; multi-binding `when-let*`/`if-let*` and
`named-let`.

`replace-regexp-in-string` with a *function* REP now works (handled in the
re-entrant `call_function` path). Destructive `plist-put` / `delete-dups`; added
`nconc`, `rassq-delete-all`, `fillarray`; `number-sequence` negative step;
`case-fold-search`; generalized-place `incf`/`decf`; `when-let*`/`if-let*`/`named-let`.
cl-lib/seq parity (verified with libs loaded): `cl-reduce :initial-value`,
`cl-mapcar` N-seq, `cl-remove-duplicates` keep-last, `seq-group-by` group order.
Added `length=`/`length<`/`length>`, `cl-typecase`, `cl-destructuring-bind`,
`string-clean-whitespace`; `cl-getf` DEFAULT.

A broad `cl-loop` subset is now implemented: numeric/`in`/`on`/`repeat`/`while`/
`until` drivers; `collect`/`append`/`nconc`/`sum`/`count`/`maximize`/`minimize`
accumulators (with `into VAR`); `with VAR = VAL`; `when`/`unless`/`if`…`else`
conditionals; `always`/`never`/`thereis`; `do`; `finally`. Not yet: parallel
`for`, `across`, destructuring.

Fixed a lexical-scope leak: a `throw`/`error` out of an inner `let` left the
scope open (`run_closure` now unwinds to its entry depth), which was the real
cause of the "void variable" failures when an ERT `should` wrapped a
`catch`/nested-`let`-emitting macro — previously worked around per-feature.
`mapcar`/`mapc`/`seq-*` accept any sequence (vector/string); added `boundp`,
`gensym`, `default-value`; hash tables print in Emacs-30 `#s(hash-table …)` syntax.
Added `cl-flet`/`cl-labels` (lexical local fns via call-rewriting; mutual/self
recursion), `let-alist`, `and-let*`, `cl-dolist`/`cl-dotimes`, `fset`/`fboundp`.
`pcase` backquote patterns (incl. dotted) now work; fixed dotted backquote reader.
Added `cl-block`/`cl-return-from`/`cl-return`, `cl-pushnew`, `cl-find-if-not`;
`cl-subseq`/`seq-subseq` are sequence-generic (optional/negative END). `cl-defstruct`
(constructor/accessors/predicate/copier, setf-able slots; instances print as
`#s(NAME …)`, `type-of`/`recordp`/`cl-struct-p` recognize them — at the time of this
round `vectorp` was still t since they were vectors underneath; superseded by R5-U,
which gave records a real `Obj::Record` type so `vectorp` is now nil). `cl-member`/`cl-assoc`/`cl-find`/
`cl-position`/`cl-count`/`cl-remove`/`cl-delete`/`cl-substitute` take `:test`/`:key`/
`:count` keyword args. Fixed `condition-case` to bind the real `(SYMBOL . DATA)`
error object (data list preserved, not stringified); added `ignore-error`,
`with-suppressed-warnings`. Fixed `#'(lambda …)` to compile to a closure.
`user-error` signals `user-error`; added `get`/`put`/`symbol-plist`,
`define-error` + seeded error conditions (so `error-message-string` matches Emacs),
`seq-let`, `macroexp-progn`, `cl-function`, and `pcase-let` destructuring.
Added `cl-letf`, `letrec`, `dlet`; nested `cl-destructuring-bind`; `seq-let` `&rest`.
`cl-defstruct` instances print as `#s(NAME …)` (type-of/recordp/cl-struct-p too).
Added `eval`; `cl-loop` numeric `for` accepts an implicit `from 0`. Exposed
`macroexpand`/`-1`/`-all` (user/prelude macros; intrinsic `when`/`unless` pass
through), `indirect-function`, `cl-sort`, `commandp`, `plistp`. Float printing now
matches Emacs (shortest form, exponential for extreme magnitudes); added the pcase
`(cl-type …)` pattern and `pcase-exhaustive`.

**Notable still-missing:** `string-fill` (word-wrapping); the `cl-loop` clauses
above.

**Still divergent (harder):** ~~pattern backreferences in regexps (the backing
engine doesn't backtrack)~~ — ✅ FIXED: swapped the matching engine to
`fancy-regex`, whose backtracking handles `\1`..`\9` while keeping the linear
`regex` fast path for backref-free patterns.

---

## Core semantics — wrong values (highest severity)

### 1. ✅ FIXED — No bignum support — silent integer overflow
- `(expt 2 100)` → `1267650600228229401496703205376`; `(* 1000000000000 1000000000000)`
  → `1000000000000000000000000`; `#xFFFFFFFFFFFFFFFF` reads as a bignum.
- Integers promote out of `i64` rather than wrapping. The feasibility note below is
  kept because it is the reason the native-op fast path and the promotion coexist
  the way they do.
- **Feasibility (investigated):** fusevm executes `+`/`-`/`*` via native ops that
  **wrap silently** — `Op::Mul => self.arith_int_fast(i64::wrapping_mul, …)`
  (`fusevm vm.rs:1104`; the Cranelift JIT path does the same). elisprs lowers hot
  arithmetic to exactly these ops on purpose (the JIT/AOT story in the README), so
  a bignum value type cannot promote on overflow without **either** (a) removing
  the native-op lowering for `+`/`-`/`*` and routing all integer arithmetic
  through host builtins with `checked_*` + promotion to a host-side
  `Obj::Bignum(num_bigint::BigInt)` — sacrificing the native fast path — **or**
  (b) changing fusevm itself (add an overflow-trap/host-fallback to the int ops).
  Both are real architecture decisions (and touch equality/printing/comparison
  too), so this is intentionally left for an explicit owner decision rather than a
  silent half-fix that only works on the interpreted path.

### 2. ✅ FIXED — `(lambda …)` in operator (head) position fails
- `((lambda (x) x) 5)` → Emacs `5`, elisprs `error: invalid-function`
- `((lambda (x &optional y) (list x y)) 1)` → Emacs `(1 nil)`, elisprs `error: invalid-function`
- `(funcall (lambda …) …)` works, so only *direct* application of a lambda form is
  broken. Very common idiom.

### 3. ✅ FIXED — `eq` on floats returns `t` (must be object identity → `nil`)
- `(eq 1.0 1.0)` → Emacs `nil`, elisprs `t`
- `el_eq` compares floats by bit pattern. `src/builtins.rs:163`
  (`Value::Float(x), Value::Float(y) => x.to_bits() == y.to_bits()`).
  `eql`/`equal` are correct; `eq` must not equate distinct float objects.

### 4. ✅ FIXED — `round` uses round-half-away-from-zero, not banker's rounding
- `(round 2.5)` → Emacs `2`, elisprs `3`
- `(round 0.5)` → Emacs `0`, elisprs `1`
- `(round -2.5)` → Emacs `-2`, elisprs `-3`
- Emacs rounds half to even.

### 5. ✅ FIXED — Float contagion lost in inlined `1+` / `1-`
- `(1+ 1.0)` → Emacs `2.0`, elisprs `2`
- `(1- 1.0)` → Emacs `1.0`, elisprs `0`
- The compiler inlines to integer opcodes `Op::Inc`/`Op::Dec`
  (`src/compiler.rs:170-176`), bypassing the correct `one_plus` builtin
  (`src/builtins.rs:115`). `(funcall #'1+ 1.0)` is correct.

### 6. ✅ FIXED — `mod` truncates a float operand
- `(mod 13.5 4)` → Emacs `1.5`, elisprs `1`

### 7. ✅ FIXED — `expt` mishandles float / negative exponents
- `(expt 2.0 0.5)` → Emacs `1.4142135623730951`, elisprs `2.0` (fractional exponent ignored)
- `(expt 2 -1)` → Emacs `0.5`, elisprs `1` (negative exponent should yield float)
- `(expt 0.0 0)` → Emacs `1.0`, elisprs `1` (result should be float)

### 8. ✅ FIXED — `string-to-number` can't parse floats / scientific notation / base arg
- `(string-to-number "1.5e3")` → Emacs `1500.0`, elisprs `1`
- `(string-to-number "ff" 16)` → Emacs `255`, elisprs `error: wrong-number-of-arguments`

### 9. ✅ FIXED — `split-string` ignores OMIT-NULLS
- `(split-string "a,b,,c" "," t)` → Emacs `("a" "b" "c")`, elisprs `("a" "b" "" "c")`

### 10. ✅ FIXED — `dotimes` / `dolist` ignore the RESULT form (3rd spec element)
- `(dotimes (i 3 i) i)` → Emacs `3`, elisprs `nil`
- `(let ((s nil)) (dolist (x '(1 2 3) s) (push x s)))` → Emacs `(3 2 1)`, elisprs `nil`
- Macros in `src/prelude.rs:122-134` never emit the result form `(caddr spec)`.

### 11. ✅ FIXED — `capitalize` only capitalizes the first word
- `(capitalize "hello world")` → Emacs `"Hello World"`, elisprs `"Hello world"`

---

## Reader — read syntax not supported

### 12. ✅ FIXED — Vector literals `[…]` not read
- `[1 2 3]` → Emacs `[1 2 3]`, elisprs `error: Symbol's value as variable is void: [1`
- `(vector 1 2 3)` works and prints `[1 2 3]`; only the literal reader is missing.
  Cascades to `(aref [10 20 30] 1)`, `(vconcat [1 2] [3 4])`, `(equal [1 2] [1 2])`, …

### 13. ✅ FIXED — Radix literals `#x` `#b` `#o` not read
- `#x1f` → Emacs `31`, elisprs `error: …void: #x1f` (same for `#b101`→5, `#o17`→15)

### 14. ✅ FIXED — Char modifier syntax `?\C-` / `?\M-` not read
- `?\C-a` → Emacs `1`, elisprs `error: …void: -a`
- `?\M-a` → Emacs `134217825`, elisprs `error: …void: -a`
- Plain `?A`→65 and `?\n`→10 work; only modifier escapes fail. `src/reader.rs:156`
  (`read_char_literal`).

### 15. ✅ FIXED — Float special-value read syntax not supported
- `1.0e+INF` → Emacs `1.0e+INF`, elisprs `error: …void: 1.0e+INF`

---

## `format` directives

### 16. ✅ FIXED — Width / precision / flags silently ignored (returned literally)
- `(format "%5d" 42)` → Emacs `"   42"`, elisprs `"%5d"`
- `(format "%-5d|" 42)` → Emacs `"42   |"`, elisprs `"%-5d|"`
- `(format "%05d" 42)` → Emacs `"00042"`, elisprs `"%05d"`
- `(format "%.2f" 3.14159)` → Emacs `"3.14"`, elisprs `"%.2f"`
- `(format "%3.1f" 3.14159)` → Emacs `"3.1"`, elisprs `"%3.1f"`
- `(format "%+d" 5)` → Emacs `"+5"`, elisprs `"%+d"`
- `(format "% d" 5)` → Emacs `" 5"`, elisprs `"% d"`
- Also `(format "%f" 3.14159)` → Emacs `"3.141590"` (6 digits), elisprs `"3.14159"`.

### 17. ✅ FIXED — Conversions `%X` `%o` `%e` `%g` unsupported (returned literally)
- `(format "%X" 255)` → Emacs `"FF"`, elisprs `"%X"`
- `(format "%o" 8)` → Emacs `"10"`, elisprs `"%o"`
- `(format "%e" 31415.9)` → Emacs `"3.141590e+04"`, elisprs `"%e"`
- `(format "%g" 100000.0)` → Emacs `"100000"`, elisprs `"%g"`

### 18. ✅ FIXED — Argument field numbers `%N$` unsupported
- `(format "%2$s %1$s" "a" "b")` → Emacs `"b a"`, elisprs `"%2$s %1$s"`

---

## Float printing

### 19. ✅ FIXED — Infinity prints `inf`, should be `1.0e+INF`
- `(/ 1.0 0)` → Emacs `1.0e+INF`, elisprs `inf` (same for `(/ 1 0.0)`)

### 20. ✅ FIXED — NaN prints `NaN`, should be `0.0e+NaN`
- `(/ 0.0 0.0)` → Emacs `0.0e+NaN`, elisprs `NaN`

---

## Missing optional args / sequence coercion

### 21. ✅ FIXED — Optional second arg unsupported on several builtins
- `(floor 7 2)` → Emacs `3`, elisprs `7` (divisor arg ignored)
- `(last '(1 2 3) 2)` → Emacs `(2 3)`, elisprs `error: wrong-number-of-arguments`
- `(butlast '(1 2 3) 2)` → Emacs `(1)`, elisprs `error: wrong-number-of-arguments`

### 22. ✅ FIXED — Sequence coercion missing (strings/chars as sequences)
- `(reverse "abc")` → Emacs `"cba"`, elisprs `error: wrong-type-argument: listp`
- `(append "ab" nil)` → Emacs `(97 98)`, elisprs `error: wrong-type-argument: listp`
- `(append '(1 2) '(3 4) 5)` → Emacs `(1 2 3 4 . 5)` (dotted tail), elisprs `error: wrong-type-argument: listp`
- `(downcase ?A)` → Emacs `97`, elisprs `error: wrong-type-argument: stringp 65` (also `(upcase ?a)`)

### 23. ✅ FIXED — Core functions present in `emacs -Q` but void in elisprs
Added: `type-of`, `functionp`, `char-or-string-p`, `sqrt`, `fround`, `ffloor`,
`fceiling`, `ftruncate`, `isnan`, `char-equal`, `logb`, `read`, `compare-strings`,
`error-message-string`, `seq-mapn` (`prin1-to-string` already present).
`format-message` is an alias of `format` here (no curved-quote translation), so it
is provided as such.

---

## Coverage — verified at parity (no bug)

Integer `/` truncation toward zero, `%`/`mod` integer sign rules, float contagion in
`+ - * = < min max`, `(/ 1 0)` arith-error, `ash`/`logand`/`logior`/`logxor`/`lognot`,
`?A`/`?\n`, dotted-pair printing, `nthcdr`/`nreverse`/`assoc`/`assq`/`alist-get`/
`member`/`memq`/`setcar`, `mapcar`/`mapconcat`/`sort`, `elt`/`aref`(via `vector`)/
`concat`/`substring` (incl. negative indices), `string-match`/`replace-regexp-in-string`,
basic `format` (`%d %s %S %c %%`), plist-get/put, `eql`/`equal`, `cond`/`and`/`or`/
`when`/`unless`/`while`/`catch-throw`/`condition-case` (incl. `arith-error`,
`wrong-type-argument`), `unwind-protect`, `let`/`let*`, lexical closures,
`funcall`/`apply`, `&optional`/`&rest` via funcall, hash tables, `car`/`cdr` of nil,
`(nth 99 …)`→nil, `number-sequence`, string utils, `intern`/`eq` on symbols, keywords,
backquote/unquote/splice.

---

# Round 2 — additional confirmed divergences (vs `emacs -Q` 30.2)

Found in a deeper second pass; all reproduced against the current binary. **Ground
truth is bare `emacs -Q --batch`** — `cl-lib` macros that are `void-function` there
(`cl-loop`, `cl-flet`, `cl-labels`, `cl-typecase`, `cl-destructuring-bind`,
`cl-reduce`/`cl-find`/`cl-position`/`cl-mapcar`/`cl-getf` with keywords,
`cl-remove-duplicates`) are **not** listed: Emacs errors too, so they aren't `-Q`
parity bugs (they'd need `(require 'cl-lib)`).

## Critical — wrong values / silent miscomputation

### R2-A. ✅ FIXED — Arithmetic silently coerces non-numbers instead of signaling
- `(+ 1 "a")` → `(wrong-type-argument number-or-marker-p "a")`, as Emacs.

### R2-B. ✅ FIXED — `wrong-type-argument` error data is one string, not separate elements
(host.rs `make_error_object`: for `wrong-type-argument`/`args-out-of-range` it re-reads the rendered
message into separate value elements via `read_all_forms`+reader — `(car 5)` → `(wrong-type-argument
listp 5)`, `(caddr e)` → `5`. Works for awkward values (strings with spaces re-read as one form).
Fixed `substring` to render its array readably (`h.print` not `as_str_cow`).
Known residual: the host-less coercion helpers `as_num`/`as_int`/`as_string` still render their bad
value via `as_str_cow`, so e.g. `(aref "abc" 'x)` yields `(wrong-type-argument numberp (obj:N))`
instead of `(… fixnump x)`; fixing needs threading `h` into those helpers — separate sweep.)

### R2-C. ✅ FIXED — `user-error` signals the `error` symbol, not `user-error`
(now signals the `user-error` symbol; verified `(condition-case e (user-error "nope") (error e))` → `(user-error "nope")`)
- `(condition-case e (user-error "nope") (error e))` → Emacs `(user-error "nope")`,
  elisprs `(error "nope")` — the two conditions can't be distinguished.

### R2-D. ✅ FIXED — Float printer doesn'	 use exponent form for large / small magnitudes
- `(prin1-to-string 1e20)` → `"1e+20"`; `1.5e-10` → `"1.5e-10"`.

## Macros / special forms

### R2-E. ✅ FIXED — `cl-incf` / `cl-decf` only accept a bare symbol, not a generalized place
(verified `(cl-incf (car l))`, `(cl-incf (aref v 1) 10)`, `(cl-incf (gethash …))` all work via setf)
- `(let ((l (list 1 2))) (cl-incf (car l)) l)` → Emacs `(2 2)`, elisprs `error: setq: expected a symbol`
- `setf` itself works on places, so the cl-incf/decf macros just don't expand through it.

### R2-F. ✅ FIXED — `setq-default` is broken
(prelude: added `set-default` + `setq-default` macro; no buffer-local model so both are global sets)
- `(setq-default x 5)` → Emacs `5`, elisprs `error: Symbol's value as variable is void: x`

### R2-G. ✅ FIXED — `pcase` backquote patterns
- `` (pcase (list 1 2) (`(,a ,b) (+ a b))) `` → `3`.
- Supported by teaching `pcase--compile` to read the reader's eager backquote
  expansion (`cons`/`quote`/literals) as structural patterns — incl. nested and
  dotted `` `(,a . ,rest) ``. Also fixed a reader bug where dotted backquote
  `` `(,a . ,b) `` mis-expanded the unquoted tail.

## Sequence / string semantics

### R2-H. ✅ FIXED — `mapcar` (and `seq-map`) reject vector/string sequences
- `(mapcar #'+ [1 2 3])` → `(2 3 4)`; `(mapcar #'+ "abc")` → `(98 99 100)`. Both match.

### R2-I. ✅ FIXED — `seq-empty-p` wrong on the empty string
(prelude: `(= 0 (length l))` so vectors/strings count too)
- `(seq-empty-p "")` → Emacs `t`, elisprs `nil`

### R2-J. ✅ FIXED — `string-blank-p` returns `t` instead of the match position
(prelude: `(string-match-p "\\`[ \t\n\r]*\\'" s)`)
- `(string-blank-p "  ")` → Emacs `0`, elisprs `t`

### R2-K. ✅ FIXED — `string-pad` 4-arg form (PADDING + START)
- `(string-pad "ab" 5 ?* t)` → `"***ab"`.

### R2-L. ✅ FIXED — `make-hash-table` print format diverges from Emacs 30
- `(make-hash-table)` → Emacs `#s(hash-table)`, elisprs `#s(hash-table size 0)`

### R2-M. ✅ FIXED — `assoc` TESTFN (3rd arg)
- `(assoc 2 '((1 . 10) (2 . 20)) #'=)` → `(2 . 20)`.

### R2-N. ✅ FIXED — Emacs-30 `sort` keyword API (`:key`/`:lessp`)
- `(sort '(3 1 2) :key #'- :lessp #'<)` → `(3 2 1)`.

## Missing builtins / constants (present in bare `emacs -Q`, void in elisprs)

All confirmed `void-function`/void-variable in elisprs while `emacs -Q` returns a value:

- **Symbols/eval:** `boundp` (`t`), `fboundp` (`t`), `gensym` (`g0`), `macrop` (`t`),
  `special-variable-p` (`nil`), `func-arity` (`(1 . 1)`), `indirect-function`,
  `featurep`/`provide`/`require`, `named-let` (`6`)
- **Constants:** `most-positive-fixnum` (`2305843009213693951`), `most-negative-fixnum`
- **Sequences:** `vconcat` (`[1 2 3 4]`), `copy-alist`, `length=`/`length<`/`length>` (`t`),
  `string-to-vector` (`[97 98 99]`), `seq-mapn` (`(4 6)`)
- **Strings/props:** `propertize` (`#("hi" 0 2 (face bold))`) + text properties,
  `string-width` (`3`), `string-distance` (`3`), `string-equal-ignore-case` (`t`)
- **Math:** `frexp` (`(0.5 . 4)`), `ldexp` (`8.0`), `copysign` (`-3.0`)

Areas probed in round 2 that PASSED (now match Emacs): `floor`/`ceiling`/`truncate`/
`round` with a divisor arg (the #21 follow-ups — fixed), `seq-reverse`,
`string-search`/`string-replace`, `cl-case`, `when-let`/`if-let`, `pcase`
`pred`/`or`/`and`/`guard`, the autoloaded `seq-` family on lists, `type-of`/`functionp`,
`prin1-to-string` (the #23 entry — now present).

---

# Round 3 — additional confirmed divergences (vs `emacs -Q` 30.2)

Third deep pass against the current binary. Ground truth = bare `emacs -Q --batch`;
`cl-*` symbols void there are excluded. None of these overlap rounds 1–2.

## Behavioral — wrong values / wrong errors

### R3-A. ✅ FIXED — String/char `\` escapes: named-control, hex, and octal all wrong
`?\a` → 7, `?\x41` → 65, `"\x41"` → `"A"`, `(string-to-list "\x41\x42")` → `(65 66)`,
`?\N{U+41}` → 65 — match emacs 30.2. **The by-NAME form does not**, and the
"all match" claim above was wrong when it was written: `?\N{LATIN SMALL LETTER A}`
is 97 in Emacs and `(unsupported-character-name "LATIN SMALL LETTER A")` here,
because the Unicode name table is not carried. Re-measured in round 18. The
original report follows.
- `?\a`→Emacs `7`, elisprs `97`; likewise `?\b`/`?\f`/`?\v`/`?\s`/`?\d` give the ASCII
  of the letter instead of the control code
- `?\x41`→Emacs `65`, elisprs `41`; `?\101` (octal)→`65` vs `1`
- `"\x41"`→Emacs `"A"`, elisprs `"x41"`; `"\101"`→`"A"` vs `"101"`; `"\C-a"`→ctrl-char vs `"C-a"`
- `(string-to-list "\x41\x42")`→Emacs `(65 66)`, elisprs `(120 52 49 120 52 50)`
- `?\N{LATIN SMALL LETTER A}`→Emacs `97`, elisprs `error: void: {LATIN`
- `src/reader.rs` `unescape` (~401-410), shared by string (~169) and char (~229) paths.
  Round-1 #14 covered only `\C-`/`\M-` modifiers — this is the rest.

### R3-B. ✅ FIXED — Symbol read-escape (`\`) unsupported
(reader.rs `read_atom`: `\` escapes the next char into the symbol name and forces a symbol — never a number/nil/t)
- `'foo\ bar` → Emacs symbol `foo bar`, elisprs `error: …void: bar`

### R3-C. ✅ FIXED — Symbol printing doesn't escape; empty symbol mis-prints
(host.rs `print_symbol_readable`: prin1 escapes special chars/control/space, leading `?`/`.`/number;
empty name => `##`; princ stays raw. Round-trips with R3-B.)
- `(prin1-to-string (intern "a b"))` → Emacs `"a\\ b"`, elisprs `"a b"` (round-trips wrong)
- `(prin1-to-string (intern ""))` → Emacs `"##"`, elisprs `""`

### R3-D. ✅ FIXED — `print-length` / `print-level` ignored
(prelude `defvar`s them special; host.rs printer threads depth + reads the limits via `print_limit`,
truncating lists/vectors with `...` for length and over-deep nesting for level)
- `(let ((print-length 3)) (prin1-to-string '(1 2 3 4 5)))` → Emacs `"(1 2 3 ...)"`, elisprs `"(1 2 3 4 5)"`
- `(let ((print-level 2)) (prin1-to-string '(1 (2 (3)))))` → Emacs `"(1 (2 ...))"`, elisprs full

### R3-E. ✅ FIXED — `format` `%x`/`%o` on negatives print two's-complement, not signed
- `(format "%x" -1)` → Emacs `"-1"`, elisprs `"ffffffffffffffff"`
- `(format "%o" -8)` → Emacs `"-10"`, elisprs `"1777777777777777777770"`

### R3-F. ✅ FIXED — `format` `#` flag unsupported (returned literally)
(verified `(format "%#x" 255)` → `"0xff"`, `(format "%#o" 8)` → `"010"`)
- `(format "%#x" 255)` → Emacs `"0xff"`, elisprs `"%#x"`

### R3-G. ✅ FIXED — `substring` doesn't bounds-check END
(builtins.rs: adjust negatives, then signal `args-out-of-range` outside `[0,len]`)
- `(substring "abc" 1 10)` → Emacs signals `args-out-of-range ("abc" 1 10)`, elisprs `"bc"`
  (round 1 checked negative indices, not over-range)

### R3-H. ✅ FIXED — `nth` on a vector returns nil instead of signaling
(builtins.rs: `nth` now walks the cons spine — improper lists work, non-cons signals listp)
- `(nth 1 [1 2 3])` → Emacs signals `wrong-type-argument listp [1 2 3]`, elisprs `nil`

### R3-I. ✅ FIXED — `last` on an improper (dotted) list errors instead of returning
(prelude: walk while `(consp (cdr l))` so the dotted tail stops the loop)
- `(last '(1 2 . 3))` → Emacs `(2 . 3)`, elisprs `error: wrong-type-argument: listp 3`

### R3-J. ✅ FIXED — `char-equal` ignores `case-fold-search`
- `(char-equal ?a ?A)` → Emacs `t` (case-fold defaults t in batch), elisprs `nil`

### R3-K. ✅ MOSTLY FIXED — `signal`/`condition-case` stringify the entire error DATA list
- `(condition-case e (signal 'my-err '(a b)) (t (cdr e)))` → `(a b)`, as Emacs.
- **Residual:** the data a *builtin* signals is rendered to text at signal time, so a
  printer variable bound around the failing call is baked into it:
  `(let ((print-length 6)) (condition-case e (elt [1 2 3 4 5 6 7 8] 99) (error e)))`
  keeps the abbreviated `[1 2 3 4 5 6 \...]` where Emacs holds the vector itself and
  prints it later, unabbreviated. Errors would have to carry values, not strings.

### R3-L. ✅ FIXED — Hex reader rejects values above i64 range (hard error)
(reader.rs `read_radix`: parses into a `BigInt` and hands it to `make_integer`, which
picks fixnum or bignum — `#xFFFFFFFFFFFFFFFF` → `18446744073709551615`, and the
negative and `#NNr` forms with it)

## Missing builtins — confirmed `emacs -Q` returns a value, void in elisprs

- **Eval/macros (high impact):** `eval` (`(eval '(+ 1 2))`→3), `macroexpand`,
  `macroexpand-1`, `macroexpand-all`, `special-form-p`, `byte-code-function-p`,
  `interactive-form`, `documentation`, `make-closure`
- **Symbols/functions:** `fset`, `defalias`, `symbol-function` (`#<subr car>`), `put`/`get`,
  `symbol-plist`, `setplist`, `fmakunbound`, `function-get`, `intern-soft` (→nil)
- **Predicates/numbers:** `fixnump` (t), `bignump`, `log` (`(log 0)`→`-1.0e+INF`),
  `logcount` (`(logcount 7)`→3)
- **Lists/cons:** `nconc`, `member-ignore-case`, `rassq-delete-all`, `car-safe`, `cdr-safe`;
  the c[ad]+r gaps `caadr`/`cadar`/`cdaar`/`cdadr`/`cddar` (void while `caaar`/`caddr`/`cdddr` exist)
- **Strings:** `substring-no-properties`, `upcase-initials`, `string-fill`,
  `string-clean-whitespace`, `string-bytes` (`"λ"`→2), `multibyte-string-p`, `char-width`,
  `string>`, `string-version-lessp`, `value<` (Emacs-30 generic `<`)
- **Records/bool-vectors:** `record` (`#s(foo 1 2)`), `recordp`, `make-bool-vector`, `bool-vector`
- **Hash/equality:** `sxhash-equal`, `sxhash-eq`, `equal-including-properties`
- **Reader/regexp/macros:** `read-from-string`, `regexp-opt`, `let-alist`, `dlet`

Areas probed in round 3 that PASSED: radix literals `#16r`/`#2r`/`#36r`/`#x`/`#b`/`#o`,
`?λ`/`"λ"` unicode, `?\C-\M-a` nesting, `?\^?`, `'()`, normal-magnitude float printing,
`(expt 0 0)`, `(sqrt -1)`→NaN, `mod`/`%` signs, `ash`/`lsh`/`logand`, `ffloor`/`fround`,
`flatten-tree`/`ensure-list`/`take`/`ntake`/`proper-list-p`/`delete`/`remq`/`delete-dups`/
`assq-delete-all`/`safe-length`, `seq-*` on lists, `format` `%c`/`%.Nf`/`%-N.Ms`/`%g`,
`string-pad`(2/3-arg)/`split-string`/`string-trim`/`mapconcat`/`read`, `pcase`
pred/and/guard, `apply-partially`, hash put/get/maphash, `string<`/`string-greaterp`,
`aref`/`elt`/`copy-sequence`/`reverse`/`sort` on vectors.

---

# Round 4 — additional confirmed divergences (vs `emacs -Q` 30.2)

Fourth pass against the current binary. Ground truth = bare `emacs -Q --batch`;
`cl-*`/`subr-x`-only symbols void there are excluded. No overlap with rounds 1–3.

## Behavioral — wrong values / wrong errors

### R4-A. ✅ FIXED — `letrec` is broken
- `(letrec ((a 1) (b (+ a 1))) (list a b))` → Emacs `(1 2)`, elisprs `error: …void: a`
- `(letrec ((f (lambda (n) (if (= n 0) 1 (* n (funcall f (1- n))))))) (funcall f 5))` →
  Emacs `120`, elisprs `error: invalid-function`. Forward/self references don't resolve
  (`letrec` not in `src/prelude.rs`).

### R4-B. ✅ FIXED — `if-let` / `when-let` only bind the FIRST clause of a multi-binding list
- `(if-let ((a 1) (b 2)) (+ a b) 'no)` → Emacs `3`, elisprs `error: …void: b`
- `(if-let (a 1) a)` (single var-form) → Emacs `1`, elisprs `error: wrong-type-argument: listp a`
- Macros at `src/prelude.rs:368-373` use only `(car binding)`. (Round 2's single nested-binding
  case passes; the multi-binding and short forms don't.)

### R4-C. ✅ FIXED — `if-let*` / `when-let*` / `and-let*` undefined
- `(when-let* ((a 1) (b 2)) (+ a b))` → Emacs `3`, elisprs `error: void-function: b`
  (the `*` variants aren't defined, so `b` evaluates as a call)

### R4-D. ✅ FIXED — `seq-let` is broken
- `(seq-let (a b) (list 1 2 3) (list a b))` → Emacs `(1 2)`, elisprs `error: …void: b`
  (also the vector-pattern form). Destructuring binder not implemented.

### R4-E. ✅ FIXED — `condition-case` ignores the `:success` handler
(host.rs `intrinsic_condition_case` Ok-branch: run a `:success` handler with VAR bound to the value)
- `(condition-case x 5 (:success (* x 2)))` → Emacs `10`, elisprs `5`
- The `:success` clause (run when BODY returns normally, VAR bound to the result) is dropped.
  `src/compiler.rs:257` / `src/host.rs:1126`.

### R4-F. ✅ FIXED — `butlast` with negative N appends a spurious `nil`
(prelude: clamp `keep` to `(min (length lst) (- (length lst) n))`)
- `(butlast '(1 2 3) -1)` → Emacs `(1 2 3)`, elisprs `(1 2 3 nil)`
- `src/prelude.rs:283` computes `keep = len - n` = 4 for n=-1 and walks `(nth 3 …)`→nil.
  Emacs returns a full copy for any N ≤ 0. (N=0 happens to work.)

### R4-G. ✅ FIXED — Printer doesn't abbreviate `quote` / `function`
(host.rs `print_list`: two-element `(quote X)`/`(function X)`/`` (` X) `` print as `'X`/`#'X`/`` `X ``)
- `(prin1-to-string '(quote a))` → Emacs `"'a"`, elisprs `"(quote a)"`
- `'(function f)` → Emacs `"#'f"`, elisprs `"(function f)"`; same under `princ`/`format "%S"`.
  `print-quoted` defaults non-nil; two-element quote/function/backquote/unquote lists should
  print with reader sugar.

### R4-H. ✅ FIXED — `format` `%e` uses wrong exponent format and drops default precision
- `(format "%e" 31415.9)` → Emacs `"3.141590e+04"`, elisprs `"3.14159e4"`
- `(format "%e" 1.0)` → Emacs `"1.000000e+00"`, elisprs `"1e0"`
- Exponent lacks sign + 2-digit zero-pad; default 6-digit precision not applied. (Round-1 #17
  had `%e` returned-literally; now implemented but mis-formatted.)

### R4-I. `format` `%g` ignores precision and the exponent-switch threshold — ✅ FIXED (R5-H)
- `(format "%.3g" 3.14159)` → Emacs `"3.14"`, elisprs `"3.14159"`
- `(format "%g" 1000000.0)` → Emacs `"1e+06"`, elisprs `"1000000"`
- Fixed in R5-H: `format_g` now implements C-printf `%g` — exponent form when the decimal
  exponent is `>= precision` (default 6) or `< -4`, precision counts significant digits,
  trailing zeros trimmed (kept with `#`), width/sign flags honored.

## Missing builtins / macros — `emacs -Q` returns a value, void in elisprs

- **Macros:** `pcase-exhaustive` (`two`), `with-suppressed-warnings`
- **Completion:** `try-completion` (`"foo"`), `all-completions` (`("foo")`), `test-completion`
  (`t`), `assoc-string` (`(assoc-string "A" '("a") t)`→`"a"`)
- **Lists/plists:** `lax-plist-get`
- **Seq:** `seq-set-equal-p` (`t`), `seq-sort-by` (`(3 2 1)`)
- **Hash tables:** `hash-table-test` (→`eql`), `hash-table-size` (→`4`)
- **Printing:** `pp-to-string` (`"(1 2)\n"`)

Areas probed in round 4 that PASSED: `while-let`, `dlet` (was R3-missing — now present),
`named-let`; `mapc`/`mapcan`/`mapconcat`(1-arg)/`assoc-default`/`plist-member`/`plist-put`/
`alist-get` DEFAULT **and** the 5-arg TESTFN form (just fixed); `take`/`ntake`/`butlast 0`/
`flatten-tree` dotted/`number-sequence` float step; the full `seq-` family on lists;
`floor`/`ceiling`/`truncate`/`round`/`ffloor`/`fround`/`fceiling`/`ftruncate` on negatives,
`natnump`/`zerop`/`logand`/`logior`/`logxor` identities, `abs`/`number-to-string`/`logb`;
`keywordp`/`symbol-name :x`/`make-symbol`/`apply #'max`; `make-vector`/`make-list`/
`make-string`/`string`/`char-to-string`/`string-to-char`/`vconcat`/`append` vector; printer
`-0.0`/dotted-cons/`%S` vector/`%s nil`; `format` `%-10s`/`%010.3f`/`%5c`/`%x`/`%d` of char;
`ignore-errors`/`ignore`/`always`/`xor`/`prog1`/`prog2`.

### R5-A. `pcase (app FN PAT)` / `(pred LAMBDA)` / `setf` places — ✅ FIXED
- `(pcase 5 ((app 1+ 6) 'yes))` → Emacs `yes`, was void
- `(pcase 3 ((pred (lambda (n) (> n 1))) 'big))` → Emacs `big`, was void (lambda as FN)
- `(let ((a (list (cons 1 2)))) (setf (alist-get 1 a) 99) a)` → Emacs `((1 . 99))`, was unsupported place
- `(let ((p (list :a 1))) (setf (plist-get p :b) 2) p)` → Emacs `(:b 2 :a 1)` (prepends new key)
- `(cl-typep 5 'integer)` → Emacs `t`, was void
- Fixed: added `pcase--apply` (handles lambda / named / curried FN), the `app` arm and a
  lambda-aware `pred` arm in `pcase--compile`; `setf--expand` places for `alist-get`/`plist-get`;
  `cl-typep`.

### R5-B. Missing `cl-*-if` count/position + `string-fill` — ✅ FIXED
- `(cl-count-if #'cl-oddp '(1 2 3 4 5))` → Emacs `3`, was void
- `(cl-count-if-not …)`, `(cl-position-if …)`, `(cl-position-if-not …)` likewise void
- `(string-fill "a b c d" 3)` → Emacs `"a b\nc d"`, was void
- Fixed: added the four `cl-*-if` predicates (honoring `:key`) next to `cl-count`/`cl-position`,
  and `string-fill` (greedy wrap at spaces).

### R5-C. Missing `cl-` integer math + `cl-oddp` negative bug — ✅ FIXED
- `(cl-floor 7 2)` → Emacs `(3 1)`; `cl-ceiling`/`cl-truncate`/`cl-round` likewise void
- `(cl-mod 7 3)`/`(cl-rem -7 3)`/`(cl-gcd 12 18 8)`→`2`/`(cl-lcm 4 6 10)`→`60`/`(cl-isqrt 17)`→`4`: all void
- `(cl-oddp -3)` → Emacs `t`, elisprs `nil` (used `(= (% n 2) 1)`, wrong for negatives)
- Fixed: added the two-value `cl-floor`/`cl-ceiling`/`cl-truncate`/`cl-round` (on the existing
  2-arg builtins), `cl-mod`/`cl-rem`, variadic `cl-gcd`/`cl-lcm`, `cl-isqrt`; `cl-oddp` now uses
  `/=`.

### R5-D. Missing `cl-` set/seq family + `cl-reduce :from-end` — ✅ FIXED
- `cl-union`/`cl-intersection`/`cl-set-difference`/`cl-adjoin`/`cl-subst`/`cl-maplist`/`cl-merge`/
  `cl-stable-sort`/`cl-delete-duplicates`/`cl-endp`: all void
- `(cl-reduce #'- '(1 2 3) :from-end t)` → Emacs `2`, elisprs `-4` (folded left, ignored `:from-end`)
- Fixed: added the listed functions (set ops honor `:test`, result orders match Emacs —
  union/intersection reversed-scan, set-difference forward); `cl-reduce` now does a right fold
  for `:from-end` and applies `:key`. (NOTE: still no `:count`/`:start`/`:end` bounding keywords
  on the `cl-remove`/`cl-position` family — tracked separately.)

### R5-E. `split-string` regexp + `cl` bounding keywords + misc — ✅ FIXED
- `(split-string "a1b2c" "[0-9]")` → Emacs `("a" "b" "c")`, elisprs `("a1b2c")` (SEPARATORS was
  matched literally, not as a regexp)
- `(cl-remove-if #'cl-oddp '(1 2 3 4) :count 1)` → Emacs `(2 3 4)`, was `wrong-number-of-arguments`
- `(cl-position 3 '(1 2 3 4 3) :start 3)` → Emacs `4`, elisprs `2`; `cl-count` ignored `:start`/`:end`
- `(format-message "use `%s'" "x")` → Emacs `"use ‘x’"` (grave/apostrophe not curve-quoted)
- `(string-version-lessp "foo2" "foo10")` → Emacs `t`, was void
- Fixed: `split_string` now compiles SEPARATORS via the regexp engine; added `:count` to the
  `cl-remove-if` family and `:start`/`:end` (via `cl--in-bounds`) to `cl-position`/`cl-count`/
  `cl-position-if`/`cl-count-if`; `format-message` curve-quotes its format string; added
  `string-version-lessp` (numeric-run compare). Resolves the `:count`/`:start`/`:end` note above.

### R5-F. Missing `cl-do`/`cl-the`/`cl-etypecase` + `cl-loop`/`cl-db` destructuring — ✅ FIXED
- `(cl-do ((i 0 (1+ i)) (s 0 (+ s i))) ((= i 4) s))` → Emacs `6` (parallel steps), was
  `Symbol's value as variable is void: s`
- `(cl-the integer 5)` → `5`; `(cl-etypecase 5 (integer 'i))`/`cl-ecase`: all void
- `(cl-loop for (a b) in '((1 2) (3 4)) collect (+ a b))` → Emacs `(3 7)`, was `let: binding
  name must be a symbol`; dotted `(k . v)` patterns errored `wrong-type-argument: listp v`
- Fixed: added the macros (`cl-do` uses temp-bound parallel stepping); `cl-loop`'s `for … in`
  now destructures a pattern via `cl-db--binds`; `cl-db--binds` handles a dotted-list tail (so
  `cl-destructuring-bind` `(a . b)` works too).
- STILL TODO: `(pcase S ((rx …) …))` — `rx` patterns inside `pcase` are unsupported (needs the
  `rx`→regexp compiler wired into `pcase--compile`).

### R5-G. Missing width/byte/type utilities — ✅ FIXED
- `(string-width "日本語")`→`6`, `(char-width ?日)`→`2`, `truncate-string-to-width`,
  `(string-bytes "héllo")`→`6`, `(subst-char-in-string ?a ?X "banana")`→`"bXnXnX"`: all void
- `(cl-type-of 5)`→`fixnum`, `(number-or-marker-p 5)`/`(integer-or-marker-p 5)`→`t`: all void
- Fixed: added all the above in the prelude. `char-width` covers the East-Asian wide/fullwidth
  ranges (→2) and combining marks (→0); `cl-type-of` refines `type-of` (`fixnum`/`null`/`cons`).
- KNOWN GAPS this sweep (deferred): `(type-of (lambda …))` → Emacs 30 `interpreted-function`
  (we return `function`); `(string-replace "" …)` should signal `wrong-length-argument`.

### R5-H. `format` `%g` C-printf semantics — ✅ FIXED
- See R4-I above (now resolved). `(format "%g" 1234567.0)`→`"1.23457e+06"`,
  `(format "%g" 0.00001)`→`"1e-05"`, `(format "%#g" 1.5)`→`"1.50000"`, all match Emacs.
- Still deferred: `%E` is invalid in Emacs (signals an error) but we emit it verbatim — minor.

### R5-I. `sort` panic / Emacs-30 keyword form + `cl-defstruct` options — ✅ FIXED
- `(sort (list 3 1 2))` (no predicate) → **Rust panic** `index out of bounds` (indexed `args[1]`
  unconditionally); now `(1 2 3)` via default `value<`.
- `(sort SEQ :key … :lessp … :reverse …)` (Emacs-30 keyword form) → `void-function: :key`; now
  supported (`:key`/`:lessp`/`:predicate`/`:reverse`).
- `(cl-defstruct (pt3 (:constructor mk)) a)` then `(mk :a 5)` → `void-function: mk`; now the
  `(:constructor NAME)` and `(:conc-name PREFIX)` options are honored.
- Fixed in `host.rs` (`merge_sort_by` now sorts `(key,item)` pairs with an optional predicate +
  `value_lt` fallback; the `sort` arm parses both call forms) and the `cl-defstruct` macro.
- STILL TODO: real `record`/`make-record`/`recordp` primitives — `cl-defstruct` rides on
  tagged vectors, so `(record 'foo 1 2)` and a true record type (distinct from `vectorp`) are
  unsupported. Architectural (needs a new heap object kind); deferred pending owner go-ahead.

### R5-J. More `seq.el` functions + `seq-partition` type — ✅ FIXED
- `seq-sort-by`/`seq-split`/`seq-positions`/`seq-remove-at-position`: all void;
  `(seq-mapcat #'list '(1 2) 'list)` → `wrong-number-of-arguments` (missing optional TYPE)
- `(seq-partition [1 2 3 4 5] 2)` → Emacs `([1 2] [3 4] [5])`, elisprs returned list chunks
- Fixed: added the four functions, gave `seq-mapcat` its TYPE arg (via `seq-concatenate`), and
  made `seq-partition` keep the input's element type.
- Note: `with-memoization` still void — its only sweep case was a degenerate misuse; skipped.

### R5-K. Transcendental float math was entirely missing — ✅ FIXED
- `(log 100 10)`→`2.0`, `(exp 1)`, `(sin 0)`, `(cos 0)`, `(tan 0)`, `(asin 1)`, `(acos 1)`,
  `(atan 1)`/`(atan 1 1)`, `(ldexp 1.5 3)`→`12.0`, `(frexp 8.0)`→`(0.5 . 4)`,
  `(copysign 3.0 -1.0)`→`-3.0`, `(cl-parse-integer "42")`: all void
- Fixed: added all the above as Rust builtins (`log` takes an optional base; `atan` does `atan2`
  with two args; `frexp` returns a `(significand . exponent)` cons) plus `cl-parse-integer` in
  the prelude. Results match Emacs (both use the platform libm).
- Deferred (architectural): `(truncate 1.0e+300)` needs bignums; `float-time`/`current-time`
  are non-deterministic so not parity-testable.

### R5-L. `cl` list/plist gaps + `cl-remove-duplicates :from-end` — ✅ FIXED
- `(cl-remove-duplicates '(1 2 1 3) :from-end t)` → Emacs `(1 2 3)` (keep first), elisprs `(2 1 3)`
- `cl-pairlis`, `cl-tailp`, `cl-ldiff`, `lax-plist-get`: all void
- Fixed: `cl-remove-duplicates` now branches on `:from-end`; added the four functions
  (`cl-tailp`/`cl-ldiff` walk the cdr chain by `eq` identity, matching Emacs).
- Note: `map-merge` (and the rest of `map.el`) are void in `emacs -Q` too — not divergences.

### R5-M. `char-equal` case-fold + `cl-assert`/`cl-check-type`/`format-spec` — ✅ FIXED
- `(char-equal ?a ?A)` → Emacs `t`, elisprs `nil` — it ignored `case-fold-search` (which
  defaults to `t`, so the comparison folds case by default)
- `cl-assert`/`cl-check-type` void (`integer` read as a variable); `format-spec` void
- Fixed: `char_equal` now folds case via `case_fold_search`; added the macros (`cl-assert`
  signals `cl-assertion-failed`, seeded as a child of `error`; `cl-check-type` uses `cl-typep`)
  and `format-spec` in the prelude.
- (Resolved in R5-N below.)

### R5-N. `cl-defgeneric` / `cl-defmethod` type-dispatch generics — ✅ FIXED
- `(cl-defgeneric area (s)) (cl-defmethod area ((s integer)) (* s s)) (area 4)` → `16`; were void.
- Implemented in the prelude: a per-name method table (`cl--generic-table`), a dispatcher that
  matches each arg against its specializer and picks the most specific applicable method
  (`integer` > `number`, `(eql V)`/`(head V)` > a plain type), unspecialized args, multi-arg
  dispatch, method redefinition (replace by equal specializers), and `cl-no-applicable-method`.
- Verified vs Emacs across 10 cases (disjoint types, specificity, eql, fallback, multi-arg).
- Follow-up DONE in R5-O: full method combination implemented.

### R5-P. `read-from-string`/`pp-to-string` + `seq-contains-p`/`remove` type + cl bits — ✅ FIXED
- `read-from-string`/`pp-to-string`/`cl-substitute-if`/`cl-mapcan`/`string-to-multibyte`/
  `multibyte-string-p`: all void
- `(seq-contains-p "abc" ?b)` → `wrong-type-argument: listp` (only handled lists)
- `(remove 3 [1 2 3])` → Emacs `[1 2]`, elisprs `(1 2)` (didn't preserve the vector type)
- Fixed: added `read_one(src,start)->(form,end)` in the reader + a `read-from-string` subr;
  `pp-to-string`/`pp`, the `cl-substitute-if[-not]`/`cl-mapcan` and uni/multibyte shims;
  `seq-contains-p` coerces via `append`, `remove` re-`vconcat`s a vector input.
- (Hit the prelude-ordering gotcha once more — `multibyte-string-p` first used `dolist` before
  it's defined; rewrote with `while`.)
- Still architectural/deferred: bool-vectors (`#&N…`), text properties (`propertize`/
  `#("x" 0 1 (…))`). (Buffer functions `with-temp-buffer`/`insert` and the full
  text-buffer/point/narrowing/`save-excursion` core landed later — see CHANGELOG.)

### R5-Q. More `cl-loop` clauses — ✅ FIXED
- `for V across SEQ`, `for V being [the|each] {elements|hash-keys|hash-values} of SRC`,
  `for V = INIT [then STEP]`, `when/unless COND return X`, `named NAME`: all errored
  (`unsupported clause` / `expected an accumulation clause, got return`).
- Fixed in the `cl-loop` macro. Subtlety: `for = then` must be modeled like the numeric `for`
  (init in `binds`, step at end in `steps`) so V is current when a later `until`/`while` test
  runs — `(cl-loop for x = 5 then (1- x) until (= x 0) collect x)` → `(5 4 3 2 1)`. `return`
  added as an action in `cl-loop--accum` (so it works inside `when`/`if`).

### R5-R. `pcase-let*` / `pcase-dolist` / pcase `seq` pattern — ✅ FIXED
- `pcase-let*` and `pcase-dolist` were undefined → `invalid-function` (the binding list parsed
  as a call). `(pcase '(1 2) ((seq a b) …))` → `unsupported pattern (seq a b)`.
- Fixed: `pcase-let*` reuses `pcase-let` (its `let*` expansion is already sequential);
  `pcase-dolist` wraps `dolist` + `pcase-let`; the `seq` pattern compiles each subpattern
  against `(elt VAL i)` under a `sequencep` guard (works on lists, vectors, strings).
- Vector patterns DONE in R5-S. `(rx …)` patterns still TODO.

### R5-S. Backquoted vector templates + pcase vector patterns — ✅ FIXED
- `` `[,a ,b] `` in value position stayed a literal vector of `(unquote a)` forms (didn't
  evaluate); as a pcase pattern it errored `unsupported pattern`.
- Fixed: `bq_expand` now folds a vector template into `(vconcat LISTFORM)` (so `,`/`,@` work);
  `pcase--compile` reads a `vconcat`-headed pattern as a vector match — `(vectorp VAL)` guard +
  match the cons-pattern against `(append VAL nil)`. Exact-length matching falls out of the
  cons pattern's `nil` terminator; non-vectors fail cleanly (the `lv` binding is guarded).
- Also hardened the `seq` pattern (R5-R) the same way so `(pcase 5 ((seq a b) …))` fails
  instead of erroring on `(elt 5 0)`.
- `(rx …)` patterns DONE in R5-T.

### R5-T. `rx` macro + `(rx …)` pcase pattern — ✅ FIXED
- `rx` was entirely void. Added a prelude `rx`→regexp-string compiler covering string/char
  literals; the named classes/anchors (`bol`/`eol`/`bos`/`eos`/`digit`/`alpha`/`space`/`word`/
  …); `seq`/`and`/`or`/`group`/`group-n`; quantifiers `*`/`0+`/`+`/`1+`/`?`/`opt`/`=`/`>=`/
  `**`/`repeat`; char sets `(any …)`/`(in …)` and `(not …)`; and `literal`/`regexp`. Matches
  Emacs's output including the single-char-`or`→`[abc]` folding.
- Wired `(rx …)` into `pcase--compile` (string-match the value, guarded by `stringp`).
- Minor remaining cosmetic gap: Emacs sorts char-set ranges (`(any "a-z" "0-9")` → `"[0-9a-z]"`,
  we emit `"[a-z0-9]"`) — functionally identical, byte order differs.

### R5-O. `cl-defmethod` method combination + `cl-coerce`/`cl-gensym`/`cl-digit-char-p` — ✅ FIXED
- A qualified method clobbered the primary: `(cl-defmethod q :before ((x integer)) …)` made
  `(q 5)` return the `:before` value (`nil`) because dedup keyed only on specializers, so the
  `:before` replaced the primary with equal specs.
- `cl-coerce`/`cl-gensym`/`cl-digit-char-p` were void.
- Fixed: methods now store a QUALIFIER (dedup keys on qualifier+specs); the dispatcher orders
  applicable methods by specificity and runs the CLOS effective method — `:around` (most
  specific first, wrapping) → `:before` (all, most specific first) → primary chain → `:after`
  (all, least specific first). `cl-call-next-method`/`cl-next-method-p` walk the chain via the
  dynamic `cl--cnm-next`/`cl--cnm-args`; exhaustion signals `cl-no-next-method`. Added the three
  `cl-` functions. Verified vs Emacs (before/after order, around wrapping, primary chaining `1 2 3`).

### R5-U. Real `record` type + `bool-vector` + `nadvice` — ✅ FIXED
- **Record slot-0 leak.** Records/cl-defstruct instances were `cl-struct-NAME`-tagged vectors, so
  `(aref (record 'foo 1 2) 0)` returned `cl-struct-foo` instead of `foo`, and `(vectorp REC)`
  was wrongly `t`. Added a real `Obj::Record` variant (slot 0 = the bare type symbol): `aref`/
  `aset`/`length`/`equal`/`copy-sequence`/`type-of`/`recordp`/print (`#s(…)`) and the `#s(NAME …)`
  reader all handle it; `record`/`make-record` are now primitives; `vectorp` is `nil` and a record
  is not a sequence (`vconcat`/`append` signal `sequencep`; `mapcar` signals here but
  NOT in Emacs, whose `mapcar1` dispatches on `VECTORLIKEP` and walks the record —
  see round 18). cl-defstruct builds records
  (bare-NAME tag; predicate walks the bare-name parent chain). This resolves the R5-I "STILL TODO"
  above. Verified vs Emacs 30.2 (14 cases, byte-for-byte).
- **`bool-vector`.** Was type-name-only. Added `Obj::BoolVector`, `make-bool-vector`/`bool-vector`,
  the `#&N"…"` reader+printer (LSB-first byte packing, print.c escaping), `aref`/`aset` (t/nil,
  non-nil stored as t)/`length`/`elt`, `bool-vector-p`, `arrayp`/`sequencep` (bool-vector is an
  array AND a sequence, not a vector), and `bool-vector-count-population`/`-subsetp`/`-not`.
  Resolves the R5-P "architectural/deferred" note. Verified vs Emacs 30.2 (32 cases, incl. the
  `(wrong-length-argument …)` shapes).
- **`nadvice`.** `advice-add`/`advice-remove`/`add-function`/`remove-function`/`define-advice`/
  `advice-member-p` were all void. Faithful port of `emacs-lisp/nadvice.el` (Emacs 30.2) into the
  prelude (`prelude::NADVICE`, loaded after the oclosure/gv substrate it needs) — advices are
  `advice` oclosures threaded into the symbol-function cell honoring `depth`. All ten combinators
  (`:around`/`:before`/`:after`/`:override`/`:filter-args`/`:filter-return`/`:before-while`/
  `:before-until`/`:after-while`/`:after-until`) work. Distinct from the glob-AOP intercept layer
  (`src/intercepts.rs`). Emacs-help cosmetics (docstring/interactive-form/print/called-interactively
  machinery, buffer-local advice places) are omitted (NAMED in the port header). Verified vs Emacs
  30.2. Still absent: legacy `defadvice` (a separate ~3.3k-line `advice.el` `ad-*` subsystem, not
  nadvice — deferred rather than shimmed).

## Round 6 — text properties, and what a wider fuzz sweep turned up

The differential fuzzer against Emacs 30.2 (`scripts/fuzz_parity.sh`) run over eight
seeds × 600 forms had six divergences; three of them were one gap.

### R6-A. Text properties do not survive the functions that copy characters — ✅ FIXED
`propertize` registered per-character plists and the printer emitted `#(…)` intervals,
but every function that *built a new string* dropped them, which is most of the ways a
propertized string is ever used.

- `(concat (propertize "a" 'x 1) "b")` → Emacs `#("ab" 0 1 (x 1))`, elisprs `"ab"`
- `(substring (propertize "abcd" 'face 'bold) 1 3)` → `#("bc" 0 2 (face bold))` vs `"bc"`
- `(upcase (propertize "ab" 'p 1))`, `(capitalize …)` → properties lost
- `(format "x%sy" (propertize "A" 'p 1))` → `#("xAy" 1 2 (p 1))` vs `"xAy"`

Fixed by `PhpHost`-style piece mapping in the host (`ElispHost::string_carry_props`):
each builder names, for every run of its result, the source string and offset the run
came from, and the per-character plists follow. Wired into `concat` (per argument, with
char-list and vector arguments contributing property-less runs), `substring` (re-based
to the slice), `upcase`/`downcase` (character-for-character), `capitalize` (via the
`elisprs--carry-text-properties` internal primitive, since it is written in elisp), and
`format`'s `%s`. `substring-no-properties` explicitly drops them again.

Padding follows Emacs: `(format "%-4s|" (propertize "ab" 'p 1))` is propertized over all
four columns because padding that *follows* the argument is inside its interval, while
`(format "%4s|" …)` leaves the leading spaces outside it.

Also fixed a printer bug the work exposed: `(p nil)` and "no properties at all" were
merged into one interval, because the plist-subset walk cannot tell a key whose value is
nil from an absent key. `(concat (propertize "ab" 'p nil) "c")` now prints
`#("abc" 0 2 (p nil))` as Emacs does.

**Not modelled:** Emacs also propagates the *format string's own* text properties onto
its literal characters. Only the `%s` argument's half is carried here.

### R6-B. `(ash N HUGE)` builds the number instead of signalling — ✅ FIXED
`(ash 3 123456788)` hung: the guard was `count > 2^30`, so a count of 1.2e8 was allowed
and the shift attempted a 15-megabyte bignum. Emacs bounds an integer at `integer-width`
bits (65536 by default) and signals `overflow-error` past it, which is now what happens —
`(ash 1 65535)` still succeeds, `(ash 1 65536)` signals, and `(ash 0 ANY)` is 0.

### R6-C. `replace-regexp-in-string` accepts invalid replacement escapes — ✅ FIXED
`search.c` allows only `\&`, `\N`, `\\` and `\?` after a backslash in replacement text
and signals `Invalid use of ‘\’ in replacement text` otherwise. Both bad cases were
silently accepted: `(replace-regexp-in-string "a" "x\\" "ab")` produced `"x\\b"` and
`(… "a" "\\q" "ab")` produced `"qb"`, where Emacs signals for each.

### R6-D. `take` / `seq-take` signal the wrong type for a non-integer N — ✅ FIXED
`(seq-take nil 'car)` gave `number-or-marker-p` where Emacs gives `integerp`, and
`(seq-take '(1 2) 1.5)` returned the list instead of signalling. `take` now requires an
integer (fns.c `Ftake`), and `seq-take` only pre-checks `number-or-marker-p` for the
non-list sequences that reach a comparison first.

### Still open after the sweep

- **`hash-table-size`** stays void. Emacs 30 reports the table's allocated *capacity*
  (`(make-hash-table)` → 0, two `puthash` later → 6), which is an artifact of its
  hashing internals; elisprs stores entries in a `Vec` and has no such number, so
  answering would mean inventing one.
- **A closure's captured environment inside an error message.** `(dotimes (i 1)
  (cl-reduce (lambda (x) …) nil))` reports the arity error with elisprs's expansion
  environment (`((--dotimes-limit-- . 1) (i . 0))`) where Emacs shows `(t)`. The lambda
  is the same one; only the env printed beside it differs.
- **Printer variables baked into a builtin's error data** — see the residual note on
  R3-K above.

---

## Round 7 — the areas the fuzz grammar never generated

`scripts/fuzz_parity.sh -n 1500 -s 1` reported **1/1500**: the generated corpus was
mined out. The gaps below came from hand-built differential probe corpora covering
what `scripts/fuzz/gen.el` does not emit — `print-circle`, binding forms, the
error-condition system, macro definition order, `cl-loop` clause shapes. The
generator now emits all of them, so this ground is fuzzed from here on.

### R7-A. `print-circle` did nothing, and a circular list hung the printer — ✅ FIXED
The printer had no notion of shared structure, and — worse — no way to stop.

- `(let ((print-circle t)) (prin1-to-string (let ((y (list 1))) (list y y))))`
  → Emacs `"(#1=(1) #1#)"`, elisprs `"((1) (1))"`
- `(let ((print-circle t)) (prin1-to-string (let ((x (list 1 2))) (setcdr (cdr x) x) x)))`
  → Emacs `"#1=(1 2 . #1#)"`, elisprs **hung forever**

The hang is the important half: the `PRINT_CIRCLE` = 200 depth guard counts
*nesting*, and `print_list` walks the cdr chain in an iterative loop, which never
grows depth — so a circular cdr appended to the output buffer until the process
died. Under an untimed harness that is indistinguishable from a stall.

Fixed with a reference-counting pre-pass (`ElispHost::scan_shared`) that runs only
when `print-circle` is non-nil and records every arena id reachable more than once;
those objects print `#N=` on first appearance and `#N#` thereafter, in conses,
vectors and records alike, including a shared/circular *tail* (`#1=(1 2 . #1#)`).
`print-circle` also had to become a `defvar` — without one, `let` bound it
lexically and the Rust printer, which reads the value cell, never saw it.

**Still open:** with `print-circle` **nil**, Emacs prints a ` . #N` marker from its
own cycle detector — `(1 2 . #2)` for a period-2 cycle, `(1 2 3 4 1 2 3 4 1 2 . #6)`
for period 4. The marker sequence (0, 2, 2, 6, 6, 6, 6 for periods 1–7) is a Brent-
style tortoise schedule that could not be reproduced from behavior alone, and no
`print.c` is vendored in this repo to port from. elisprs now detects the cycle with
a Floyd tortoise and takes print.c's *other* branch — `error "Apparently circular
structure being printed"`. It terminates, which beats hanging, but it is a NAMED
divergence until the real schedule can be ported.

### R7-B. `dolist` reused one binding for every iteration — ✅ FIXED
subr.el binds the variable with a `let` *inside* the loop; elisprs hoisted it into
the enclosing `let` and `setq`'d it each pass. Invisible until a closure escapes:

- `(let (r) (dolist (x '(1 2 3) r) (push (lambda () x) r)) (mapcar #'funcall r))`
  → Emacs `(3 2 1)`, elisprs `(nil nil nil)` — every closure shared one cell.

### R7-C. An `error` handler caught `quit` — ✅ FIXED
`condition-case` matched a handler named `error` unconditionally instead of
consulting the signal's `error-conditions`, and `define-error` had separately given
`quit` the default parent `error` (data.c seeds it with `(quit)` alone).

- `(condition-case nil (signal 'quit nil) (error 'caught) (t 'top))`
  → Emacs `top`, elisprs `caught`

Only `t` is a catch-all. `error` now matches a signal whose chain contains `error`,
plus the internal Rust-string errors that carry no `define-error` registration.

### R7-D. An `unwind-protect` cleanup that signalled was swallowed — ✅ FIXED
The cleanup's result was discarded (`let _ =`), so a failure inside a cleanup form
vanished and the body's error propagated in its place.

- `(condition-case e (unwind-protect (error "in") (error "cleanup")) (error (cadr e)))`
  → Emacs `"cleanup"`, elisprs `"in"`

### R7-E. A macro was unusable in the form that defined it — ✅ FIXED
- `(progn (defmacro m (a b) (list 'list a b)) (m 1 2))`
  → Emacs `(1 2)`, elisprs `error "macro called as a function"`

Expansion walked the whole `progn` before the `defmacro` had run, so the use site
compiled as a function call. `defmacro` siblings are now installed *during*
expansion — what Emacs's byte-compiler does explicitly, and what its interpreter
gets for free by evaluating `progn` forms one at a time.

### R7-F. `cl-loop` `while`/`until` tested the previous iteration — ✅ FIXED
They were folded into the `while` test, which runs *before* the `for` clause steps
its variable — so on the first pass the variable was still nil.

- `(cl-loop for i in '(1 2 3) while (< i 3) collect i)`
  → Emacs `(1 2)`, elisprs `wrong-type-argument number-or-marker-p nil`

They now emit where they appear and exit through a separate `--cl-loop-end--` tag,
because a while/until exit is a *normal* termination: the accumulator and `finally`
still have to produce the value (`… while (< i 3) collect i finally return 'fin`
is `fin`, not the collected list).

### R7-G. `cl-loop` `downfrom … to` never ran — ✅ FIXED
`to` was unconditionally `<=`, so the guard was `(<= 3 1)`.

- `(cl-loop for i downfrom 3 to 1 collect i)` → Emacs `(3 2 1)`, elisprs `nil`

### R7-H. Smaller confirmed divergences — ✅ FIXED
- `(type-of (lambda ()))` → `interpreted-function` (Emacs 30 renamed it), and a
  macro's function cell is a `(macro . FUNCTION)` cons, so `type-of` says `cons`.
- `(with-output-to-string (print 'a))` → `"\na\n"`: print.c writes a newline
  *before* the object as well as after, which is what separates successive `print`s.
- `(symbol-value :a)` → `:a`; a keyword is its own value, not `void-variable`.
- `(cl-letf* ((x 1)) x)` → `1`; a plain-symbol place must become an ordinary `let`
  (cl-macs.el does this), since saving the old value first *reads* an unbound `x`.
- `(macroexpand '(cl-incf x))` → `(setq x (1+ x))`, not `(progn (setq x (+ x 1)))`.
  A duplicate `cl-decf` definition shadowing the first was removed at the same time.
- `cl-psetq` and `substitute-command-keys` were void.

### R7-I. What the widened generator found on its first run — partly ✅ FIXED
Re-running `scripts/fuzz_parity.sh -n 1500 -s 1` with the new clause shapes took
the count from **1/1500** (the old grammar, mined out) to **14/1500** — all of them
in functions this round had not touched, i.e. shapes the corpus had never produced.
Four are fixed, taking it to **11/1500**; regenerating the *pre-change* corpus from
`HEAD:scripts/fuzz/gen.el` still gives exactly **1/1500**, so nothing regressed.

Fixed:

- `(error-message-string nil)` → Emacs `"peculiar error"`, elisprs `"nil"`; and
  `(error-message-string '(t nil))` → `"peculiar error: nil"` vs `"t: nil"`. A car
  with no `error-conditions` chain does not name a condition.
- `(seq-into "ab" 'foo)` → Emacs signals `Not a sequence type name: foo`; elisprs
  handed the string back.
- `(cl-rem 7.5 2)` → Emacs `1.5`, elisprs `wrong-type-argument integer-or-marker-p`.
  cl-lib.el builds `cl-rem`/`cl-mod` from `cl-truncate`/`cl-floor`, so they take
  floats; `%`/`mod` do not.
- `(last (cons "z" 1.5) 7)` → Emacs `("z" . 1.5)`, elisprs `wrong-type-argument
  listp 1.5` — it measured the list with `length`, which an improper list has none
  of. `safe-length` now.

Still open from that run (all error-data shape, both engines signal or both
return; none is a wrong *value* in the ordinary case):

- `cl-gcd`/`cl-lcm`/`cl-adjoin` name a different predicate in the
  `wrong-type-argument` data than Emacs does (`numberp` vs `number-or-marker-p`,
  `sequencep` vs `listp`), because a different internal check is reached first.
- `compare-strings` and `seq-position` accept a bad START/index where Emacs
  signals `wrong-type-argument integerp`.
- `cl-some`/`format` report the *second* wrong argument where Emacs reports the
  first, an argument-evaluation-order artifact.

### R7-J. Loop-variable capture and nested `cl-flet` scoping — ✅ FIXED
A cross-frontend sweep flagged "one environment per call frame, no block scopes"
(closures made in a loop all sharing one binding). elisprs's **core environment
model is not affected**: `let`/`let*` create a fresh binding on every execution,
a binding does not leak past its body, and `unwind-protect` / `catch`-`throw`
crossing a `let` all restore correctly — 46 of 51 probes matched Emacs on the
first run, and the failures were confined to the MACRO layer, where a desugaring
had hoisted the loop variable out of the loop.

- `(let ((fs '())) (dotimes (i 3) (push (lambda () i) fs)) (mapcar #'funcall (nreverse fs)))`
  → Emacs `(0 1 2)`, elisprs `(3 3 3)` — the classic signature, and note it leaked
  the *post-loop* value, not even the last iteration's. Same defect and same fix
  as R7-B: subr.el runs the body inside `(let ((VAR counter)) …)`.
- `(cl-flet ((f (n) (* n 2))) (cl-flet ((f (n) (+ n 1))) (f 5)))` → Emacs `6`,
  elisprs `error "malformed lambda list"`. The call-site rewriter descended into
  the nested form's BINDING LIST and rewrote the binding's own head to
  `(funcall G_outer (n) …)`. It now skips a nested `cl-flet`/`cl-flet*`/`cl-labels`
  binding list and drops the names it binds from the alist for its body
  (`cl-labels` binding bodies see the inner names, `cl-flet` bodies do not).

`cl-loop`'s `for` variable is hoisted in **Emacs too**, so `(cl-loop for i from 0
below 3 do (push (lambda () i) fs))` agrees with Emacs without change — matching
Emacs is the contract, not an idealized per-iteration rule.

**Not applicable: thrown values across a coroutine boundary.** elisprs has no
coroutine machinery — `iter-defun`, `iter-yield`, `generator.el`, `corosensei` and
`GenContext` have zero occurrences in `src/` or `Cargo.toml`. Non-local exits are
plain Rust `Err` returns through `--catch--`/`--unwind--`/`--condition-case--`
intrinsics that take lambda thunks (`host.rs`), with the error object carried in
the host's `pending_error`/`pending_throw` slots; there is no context swap that
could strand them.

### R7-K. Closures always capture lexically, even under `lexical-binding` nil — ✅ FIXED in round 8 (R8-A)
Probing the same forms through `(eval FORM nil)` (dynamic binding) found one
precise, systematic gap: 14 of 17 probes matched, and all three failures are the
same cause — a `lambda` captures its free variables lexically regardless of the
binding mode.

- `(eval '(funcall (let ((x 1)) (lambda () x))) nil)` → Emacs `void-variable x`
  (the binding is gone by call time), elisprs `1`.
- `(eval '(let (fs) (dotimes (i 3) (push (lambda () i) fs)) …) nil)` → Emacs
  `void-variable i`, elisprs `(0 1 2)`.

`eval`'s LEXICAL argument does control the starting *environment* (`(eval 'x t)`
correctly signals `void-variable` rather than leaking the caller's scope), and
`let`/`let*`/`setq`/`defun` all behave identically under both modes. Only closure
*creation* ignores the mode. Closing it means a dynamic closure kind in
`compiler.rs`, with free variables resolved at call time instead of captured —
substrate work, not a prelude change, so it is named rather than half-done.
`(defvar lexical-binding nil)` in the prelude already documents that this
milestone binds dynamically.

### Still open after round 7

> Superseded by round 8 below: the `setf` entry was only half right (its
> *semantic* half is fixed — see R8-C), and the `type-of` and deep-recursion
> entries are fixed (R8-G, R8-D). Only the backquote and `hash-table-size`
> entries survive. Kept as written for the record.

- **`(prin1-to-string '`(a ,b ,@c))`** → Emacs `` "`(a ,b ,@c)" ``, elisprs
  `"(cons 'a (cons b (append c nil)))"`. The reader desugars backquote eagerly, so
  the backquote form is gone before anything can print it. Emacs's reader builds
  `` (` (a (, b) (,@ c))) `` and leaves the expansion to the `` ` `` macro; matching
  it means moving expansion out of `reader.rs` into a macro, which changes what
  every quoted-backquote datum in the prelude looks like — too broad to land here.
- **`(macroexpand '(setf (car x) 1))`** → Emacs `(let* ((v x)) (setcar v 1))`,
  elisprs `(progn (setcar x 1))`. Emacs routes every place through `gv-letplace`,
  which binds a temporary; elisprs's `setf` substitutes the place form directly.
  The two agree on every value and on evaluation count for the places `setf`
  supports — only the printed expansion differs — so this is shape, not semantics.
- **`(type-of (symbol-function 'when))`** → Emacs `cons`, elisprs `symbol`.
  `when`/`unless` are compiler intrinsics here with no function cell at all; the
  `macroexpand` family already consults `expand_intrinsic_macro` to compensate, but
  `symbol-function` has nothing to return.
- **`hash-table-size`** stays void, for the reason already recorded above: Emacs
  reports allocated capacity (`:size 10` → 10; five entries in a `:size 1` table →
  24), an artifact of its hashing internals that elisprs's `Vec` has no analogue
  for. Answering would mean inventing a number.
- **Deep recursion overflows the Rust stack.** `(cl-labels ((go (n acc) (if (= n 0)
  acc (go (1- n) (+ acc n))))) (go 100 0))` aborts with `fatal runtime error: stack
  overflow`; it survives at depth 60 and dies by 80, while Emacs handles 100
  comfortably. Each elisp frame costs several native frames, so this is a
  substrate-level fix (a growable stack, or trampolining `run_closure`), not a
  prelude one.

---

## Round 8 — dynamic binding, generalized places, and the AOT numeric contract

Round 7 left `scripts/fuzz_parity.sh -n 1500 -s 1` at **11/1500** on the widened
generator and named four open items. All eleven generator divergences are closed
and the corpus is at **1500/1500**; four of the five named items are closed too.

### R8-A. Closures captured lexically even under `lexical-binding` nil — ✅ FIXED

The round-7 entry (R7-K) measured this as "14 of 17 probes match". That
understated it, because the probes were run in one mode. Evaluating the SAME
corpus twice — `(eval FORM t)` and `(eval FORM nil)` — separates the columns:

| | before | after |
|---|---|---|
| `lexical=t` | 45/45 | 45/45 |
| `lexical=nil` | **35/45** | 45/45 |

Ten of the 45 forms have a mode-dependent answer in Emacs, and those ten were
*exactly* the ten failures: the engine answered every form as though it were
lexical, so the `t` column could never fail and matching it proved nothing.

There is now a dynamic closure kind. `Obj::Closure` carries a `dynamic` flag
(`host.rs`); `ElispHost::dynamic_binding` is a dynamic-extent mode that `eval`
installs from its LEXICAL argument and `run_closure` re-installs for the duration
of every call, so the mode travels with the function rather than with the `eval`
that made it. Under it, `bind_here` puts *every* symbol on the specstack and
`instantiate_closure` captures nothing.

- `(eval '(funcall (let ((x 1)) (lambda () x))) nil)` → `(void-variable x)`; with
  `t` it is `1`. LEXICAL omitted defaults to nil, as in Emacs.
- `(eval '(let (fs) (dotimes (i 3) (push (lambda () i) fs)) …) nil)` →
  `(void-variable i)`.
- A dynamic function prints a **`nil`** environment where a lexical one with
  nothing captured prints `(t)`: `(eval '(let ((x 1)) (lambda (y) x)) nil)` is
  `#[(y) (x) nil]`. That is the only way to tell the two apart from Lisp, so the
  printer distinguishes them.
- Parameters bind dynamically, so a callee sees them:
  `(progn (defun g () x) (funcall (eval '(lambda (x) (g)) nil) 7))` → `7`, while
  the same with `t` is `(void-variable x)`.

The default stays lexical — elisprs's own prelude and every file it loads are
lexical, and nothing but `eval` with a nil LEXICAL enters the mode.

### R8-B. The AOT runtime installed no numeric contract at all — ✅ FIXED

`fusevm_aot_register_builtins` (`src/aot_runtime.rs`) set the extension handlers
and nothing else — no `set_numeric_hook`, no `set_fixnum_range` — while
`run_chunk` sets both on the interpreted VM. An AOT-compiled program therefore
ran fusevm's native `i64` ops with no promotion path. Reproduced end-to-end
through elisprs's own `--aot` on real arithmetic at `most-positive-fixnum`
(same source, three engines):

| form | emacs 30.2 | interpreted | AOT (before) |
|---|---|---|---|
| `(+ most-positive-fixnum 1)` | `2305843009213693952` | same | same |
| `(bignump (+ most-positive-fixnum 1))` | `t` | `t` | **`nil`** |
| `(fixnump (+ most-positive-fixnum 1))` | `nil` | `nil` | **`t`** |
| `(* 4611686018427387903 4611686018427387903)` | `21267647932558653957237540927630737409` | same | **`0.0`** |
| `(+ 9223372036854775807 1)` | `9223372036854775808` | same | **`1.0`** |
| `(* 1000000000000 1000000000000)` | `1000000000000000000000000` | same | **`2003764205206896640`** |

The `bignump`/`fixnump` rows are the sharp ones: no `i64` overflow is involved at
all, so they fail on the missing *range* alone. After the fix the AOT binary
matches Emacs on every row, and on a second 13-form probe covering the 2^31
boundary and hot loops (where a trace is compiled). `tests/aot_numeric_contract.rs`
pins it by driving the registration hook directly, so it needs no `cc`.

Two notes, because they bound the claim:

- The fix is entirely inside elisprs. fusevm is a shared VM with many dependents
  and was not touched.
- `elisp --aot-exe` still fails to link on macOS: the `sysinfo` dependency needs
  `-framework IOKit`, which `aot.rs`'s link line omits. The measurements above
  were taken by linking the `--aot` object by hand with that flag added. Not
  fixed here, and unrelated to the numeric contract.

### R8-C. Read-modify-write places evaluated their subforms more than once — ✅ FIXED

Round 7 recorded the `setf` gv gap as "shape, not semantics", asserting the two
"agree on every value and on evaluation count". That is true of `setf` itself and
false of every macro built on it. `push`/`pop`/`incf`/`decf`/`cl-incf`/`cl-decf`/
`cl-callf`/`cl-callf2`/`cl-pushnew` mention the place two or three times, and
substituting the place FORM at each mention re-ran its subforms:

- `(let ((n 0) (l (list 1 2))) (cl-incf (car (progn (setq n (1+ n)) l))) n)`
  → Emacs `1`, elisprs `2`
- `(let ((n 0) (l (list 1 2 3))) (pop (cdr (progn (setq n (1+ n)) l))) n)`
  → Emacs `1`, elisprs `3`

A wrong number of side effects, not a wrong printed expansion. All nine macros
now go through one helper (`setf--place-once`) that rebinds each non-copyable
subform to a temporary, mirroring what `gv-letplace` does. A *symbol* subform is
deliberately left alone, exactly as gv.el does: re-reading a variable has no
side effect, and some setters assign to the subform itself — `(setf (nthcdr 0 l) v)`
is `(setq l v)` — which a temporary would redirect away from the caller.

`setf`'s own printed expansion still differs from Emacs's (`(progn (setcar x 1))`
vs `(let* ((v x)) (setcar v 1))`); that part really is shape, and rewriting
`setf--expand` onto `gv-get` is left for its own change.

### R8-D. Deep recursion aborted the process — ✅ FIXED

`(cl-labels ((go (n acc) …)) (go 100 0))` died with `fatal runtime error: stack
overflow`. Two independent causes, both now addressed:

- **No limit existed.** Emacs's eval.c raises `excessive-lisp-nesting` *before*
  the native stack runs out, so runaway recursion is catchable. `run_closure`
  now counts frames against `max-lisp-eval-depth` (defvar'd at 1600, clamped up
  to a floor of 100 exactly as eval.c does), and
  `(condition-case e (letrec ((f (lambda () (funcall f)))) (funcall f)) (error e))`
  answers `(excessive-lisp-nesting 1601)` — Emacs's value.
- **The stack was the platform default.** Each elisp frame costs several native
  frames. Everything now runs on a thread with `elisprs::INTERP_STACK_BYTES`
  (512 MiB of *address space*; pages are backed only as touched). Depth went from
  dying by 80 to completing at 3000. The constant lives in `lib.rs` so the binary
  and the tests share one definition — a cargo test thread's default 2 MiB is
  smaller than what the old ceiling had.

### R8-E. The eleven generator divergences — ✅ ALL FIXED

`scripts/fuzz_parity.sh -n 1500 -s 1`: **11/1500 → 1500/1500**. Four causes:

- **`error-message-string` is now print.c's `print_error_message`, ported
  statement for statement** (4 of the 11). Every corner is observable: the
  `error` symbol is special-cased *before* any property lookup, so
  `(error-message-string '(error 1 2))` is `"peculiar error: 2"`; every other
  ERRNAME goes through `get`, whose `CHECK_SYMBOL` is what makes
  `(error-message-string '(1 2))` signal `(wrong-type-argument symbolp 1)`; the
  data walk is `cdr-safe` + "while CONSP", so a dotted tail is dropped rather
  than signalled; an EMPTY message suppresses the separator
  (`'(error "" 1 2)` → `"1, 2"`); and `file-error`, `end-of-file` and
  `user-error` print their data with `princ`, which is the whole difference
  between `(user-error "a" "b")` → `"a, b"` and a *child* of user-error with the
  same data → `"\"a\", \"b\""`. Along the way `get`/`put`/`symbol-plist`/
  `setplist` gained the `CHECK_SYMBOL` they were missing, `function-get` became
  subr.el's symbolp-guarded loop, and the twenty standard error symbols
  data.c/fileio.c seeds (the whole `file-error` family, `range-error`,
  `overflow-error`, `no-catch`, …) are registered, so `condition-case` can
  dispatch a `file-error` handler onto `file-missing`.
- **`compare-strings` now runs fns.c's `validate_subarray`** (3 of the 11). A
  non-integer START/END is `(wrong-type-argument integerp BOUND)`; elisprs
  silently defaulted it and answered a comparison. Negative bounds count from the
  end, an out-of-range pair is `args_out_of_range_3`, and a too-large positive
  END is clamped first, "for backward compatibility", exactly as in C.
- **`cl-gcd`/`cl-lcm`/`cl-floor`/`cl-ceiling`/`cl-truncate`/`cl-round`/`cl-mod`/
  `cl-rem`/`cl-adjoin` are cl-extra.el's and cl-lib.el's definitions verbatim**
  (4 of the 11). The exact expressions matter, not just the values: `cl-gcd`'s
  `(/= b 0)` tests B before touching A, so `(cl-gcd 100 'car)` names `car` under
  `number-or-marker-p`; `(% a (setq a b))` reads the OLD `a`, so
  `(cl-lcm "" 65535)` reports `integer-or-marker-p`; `cl-truncate` tests
  `(>= y 0)` before dividing, so `(cl-rem 1.0e+INF '(1 2))` names the list under
  `number-or-marker-p`; and `cl-adjoin`'s no-keys path is literally `memq`, so
  `(cl-adjoin "" t)` is `(wrong-type-argument listp t)` where a `seq-some`
  paraphrase said `sequencep`.
- The eleventh was `seq-position`, which was `compare-strings` underneath.

### R8-F. `sort` with a nil PREDICATE — ✅ FIXED

The one divergence the *old* generator still produced. Emacs 30 documents
PREDICATE as defaulting to `value<`, and passing nil takes that default;
elisprs funcalled it. `(sort '(3 1 2) nil)` → `(1 2 3)`, `:lessp nil` likewise,
and `(sort '(t "010") nil)` → `(type-mismatch "010" t)`. The Rust default-order
helper now delegates its non-numeric/non-string cases to the prelude's `value<`
rather than carrying a second, weaker copy of the same order.

### R8-G. `type-of` of an intrinsic's function cell — ✅ FIXED

`when`/`unless` are lowered by name in `compiler.rs` and own no function cell, so
`(type-of (symbol-function 'when))` answered `symbol` where Emacs answers `cons`.
They now register the `(macro . FUNCTION)` pair subr.el defines, consulted by
`symbol-function` / `fboundp` / `indirect-function` only. It is deliberately kept
OUT of the real function cell: putting it there would make `resolve_function` —
and therefore `macroexpand_1` on the compile path — treat every `when` in the
prelude as a macro call to run, losing the `compile_when` lowering.

### Still open after round 8

- **Reader-level backquote preservation** — unchanged from round 7, and for the
  same reason: `pcase`'s backquote patterns are specified against the reader's
  eager expansion, so moving expansion into a macro changes what every
  quoted-backquote datum in the prelude looks like. Too broad to land beside this
  round's work.
- **`setf`'s own gv expansion shape** — see R8-C. The *semantic* half is fixed;
  the printed expansion still differs.
- **`hash-table-size`** stays void — Emacs reports allocated capacity, which
  elisprs's `Vec` has no analogue for. Answering would mean inventing a number.
- **`print-circle` nil's ` . #N` marker** — the Brent-style schedule
  (0, 2, 2, 6, 6, 6, 6 for periods 1–7) could not be derived from behavior and no
  `print.c` is vendored to port it from. elisprs terminates with a named
  divergence instead of hanging, which is the right trade.
- **`aset` on a string** is `(wrong-type-argument arrayp …)`; Emacs mutates in
  place (`(let ((s (copy-sequence "abc"))) (aset s 1 ?z) s)` → `"azc"`). elisprs
  strings are `fusevm::Value::Str(Arc<String>)` — an immutable value, not a heap
  object with identity — so in-place mutation would only affect the one `Value`
  that happened to be aset, not every holder. Same constraint `fillarray` already
  records. Substrate work. The error data was fixed to name the offender.
- **A warm script cache can re-intern a `make-symbol` result.** Running the fuzz
  corpus warms the cache for `drive.el`; a later run of the *same* driver then
  finds `(intern-soft "a,b,,c")` non-nil, because the corpus contains
  `(make-symbol "a,b,,c")` and the heap image claims the name back on import.
  Pre-existing (the `interned` flag added in the round-1 cache fix covers the
  prelude's uninterned symbols but not one created at runtime by the script
  itself). It makes fuzz counts cache-state-dependent, so the numbers above were
  all taken with `ELISPRS_CACHE=0` and a cleared shard.

---

## Round 9 — cycles in the printer, and the classes the fuzzer could not reach

Round 8 ended with `scripts/fuzz_parity.sh -n 1500 -s 1` at **1500/1500** and five
named items. Two of those five were already closed by round 8 itself and are
re-verified below; the `print-circle` nil marker is closed; and re-running the
*same* widened generator with **fresh seeds** found 25 divergences the seed-1
corpus never produced — 19 of which are closed here.

### Regression control

The point of the control is that the widened generator finds new SHAPES rather
than regressions, so the corpora from every generator generation are re-scored
before and after. Corpora regenerated at `-n 1500 -s 1` from
`scripts/fuzz/gen.el` as of `6e000a3dad` (pre-widening), `899a868908` (round 7's
widening) and `HEAD`:

| generator | before this round | after this round |
|---|---|---|
| `6e000a3dad` (old) | 1500/1500 | 1500/1500 |
| `899a868908` (round 7 widened) | 1500/1500 | 1500/1500 |
| `HEAD` (round 8 widened) | 1500/1500 | 1500/1500 |

Note for anyone reading round 8's numbers: the old generator's historical score
of **1/1500** was its state *before* round 8. R8-F closed that one divergence
(`sort` with a nil PREDICATE), so the old corpus has scored 0 since then. The
number to preserve going forward is **0**, not 1.

Fresh seeds on the round-8 generator, `-n 1500` each:

| seed | before | after |
|---|---|---|
| 2 | 8 | 2 |
| 7 | 2 | 1 |
| 42 | 4 | 1 |
| 2026 | 6 | 1 |
| 31337 | 5 | 1 |
| **total** | **25** | **6** |

A corpus at 100% means the current seeds are exhausted, not that the frontend is
correct. Every seed above is new work, on an unchanged grammar.

### R9-A. `print-circle` nil printed no ` . #N` marker — ✅ FIXED

Round 8 left this open because "the Brent-style schedule (0, 2, 2, 6, 6, 6, 6 for
periods 1–7) could not be derived from behavior and no `print.c` is vendored".
It is derivable — from the algorithm, not from the seven cases. Emacs 30.2's
`print.c` carries a Brent teleporting tortoise inside its `PE_list` continuation
(`tortoise`, step countdown `n`, step period `m`, `tortoise_idx`), and the marker
prints `tortoise_idx`: the tortoise's position at its LAST TELEPORT, not the
cycle's period. The teleport takes precedence over the equality test, so the
index can only ever be 2^k − 2 — which is what generates 0, 2, 2, 6, 6, 6, 6 for
periods 1–7 without anyone choosing those numbers.

`print_list` (`src/host.rs:2646`) is now that state machine. Fitting seven
constants would not have survived the check that mattered: the marker's index is
only half the output, and how far the list unrolls before it depends on the
leading non-cycle prefix as well as the period. Verified over a 6×13 grid of
(prefix 0,1,2,3,5,8) × (period 1..13) — 78 shapes, byte-identical:

```
rho=0  lam=1   (0 . #0)
rho=0  lam=4   (0 1 2 3 0 1 2 3 0 1 . #6)
rho=3  lam=1   (-3 -2 -1 0 0 0 0 . #6)
rho=8  lam=13  (-8 -7 -6 -5 -4 -3 -2 -1 0 1 2 3 4 5 6 7 8 9 10 11 12 0 1 2 3 4 5 . #14)
```

### R9-B. …and no `#N` back-reference either — ✅ FIXED

The same `NILP (Vprint_circle)` block in print.c has a second half nobody had
noticed was missing: `being_printed[]`, the chain of objects open at every
shallower depth, scanned with `BASE_EQ` to print `#I` — no dot, no trailing `#`.
That is what terminates a cycle closing through a CAR, or through a vector,
record or hash-table slot, rather than through the cdr chain. elisprs signalled
"Apparently circular structure being printed" for all of them.

`ElispHost::print_being` (`src/host.rs:497`), scanned in `print_inner`
(`src/host.rs:2388`).

| form | emacs 30.2 | elisprs before | after |
|---|---|---|---|
| `(let ((x (list 1))) (setcar x x) x)` | `(#0)` | *signalled* | `(#0)` |
| `(let ((v (vector 1 2))) (aset v 0 v) v)` | `[#0 2]` | *signalled* | `[#0 2]` |
| `(let ((r (record 'foo 1))) (aset r 1 r) r)` | `#s(foo #0)` | *signalled* | `#s(foo #0)` |
| `(let ((h (make-hash-table))) (puthash 'k h h) h)` | `#s(hash-table data (k #0))` | *signalled* | same |
| `(let ((a (list 1 2 3))) (setcar (nthcdr 2 a) a) a)` | `(1 2 #0)` | *signalled* | `(1 2 #0)` |

### R9-C. The `PRINT_CIRCLE` ceiling fired under `print-circle` t — ✅ FIXED

Both mechanisms above sit inside `if (NILP (Vprint_circle))`, and so does the
depth ceiling that raises "Apparently circular structure being printed". With the
label table on there is no ceiling: every container that can close a cycle
carries a `#N=` instead. elisprs applied it unconditionally, so a deep but
perfectly finite structure signalled where Emacs prints it.

- `(let ((print-circle t)) (prin1-to-string DEEP-250))` → Emacs prints
  `((((((((((((((((((((…`; elisprs signalled. Now prints.
- With `print-circle` nil the ceiling still applies and still signals, unchanged.

Termination under `print-circle` t therefore rests entirely on the candidate set,
so `print_preprocess` now covers every container the printer recurses into —
cons, vector, record, char-table, closure, hash-table — matching
`PRINT_CIRCLE_CANDIDATE_P`.

### R9-D. `print-level` truncated vectors and records — ✅ FIXED

print.c tests `Vprint_level` in exactly ONE place: `case Lisp_Cons`. Only a list
is ever replaced by `...`. A vector or record still costs a level (`print_depth++`
runs for every object) but can never be truncated itself. elisprs checked it in
the vector and record branches too.

| form (`print-level` 2) | emacs 30.2 | elisprs before |
|---|---|---|
| `[[[[1]]]]` | `[[[[1]]]]` | `[[...]]` |
| `#s(a #s(b #s(c #s(d 1))))` | unchanged | `#s(a #s(b ...))` |
| `(([[(1)]]))` | `(([[...]]))` | `((...))` |
| `(1 [2 (3 [4 (5)])])` (level 3) | `(1 [2 (3 [4 ...])])` | `(1 [2 (3 ...)])` |

### R9-E. `print-circle` numbered its labels in the wrong ORDER — ✅ FIXED

Found by a 400-trial randomized differential over circular/shared object graphs
(4 printer modes each), not by the form fuzzer. The `#N=` number is assigned in
print.c's `print_preprocess`, at the moment an object is met for the SECOND time
in a car-before-cdr DFS — **not** when it is finally printed. elisprs numbered on
first print. The two orders differ whenever the object printed first is
met-twice later than one printed after it:

- Emacs: `([#2=#s(r #s(r 0)) [#1=(9 . 9) #s(r 3)]] #1# (#2# 3))`
- elisprs before: `([#1=#s(r #s(r 0)) [#2=(9 . 9) #s(r 3)]] #2# (#1# 3))`

`print_preprocess` (`src/host.rs:2239`) is now print.c's explicit-stack DFS, and
`print_labels` carries `Vprint_number_table`'s own status encoding (`0` = `Qt`,
`-N` = assigned-not-printed, `N` = printed), read by `circle_label`
(`src/host.rs:2316`).

**Randomized differential, 400 trials × 4 modes (`print-circle` nil / t,
`print-length` 4, `print-level` 3) = 1600 lines per seed:**

| stage | divergent lines |
|---|---|
| before | 768 (all `print-level`) |
| after R9-D | 112 (all label ordering) |
| after R9-E | **0** |

Re-run on four further seeds (7, 4242, 99991, 31337): **0 / 6400**.

### R9-F. `nthcdr` rejected a bignum index and HUNG on a circular list — ✅ FIXED

The sharper half is the hang: `(nthcdr 4611686018427387903 CYCLE)` counted down
one cdr at a time and never returned. fns.c `Fnthcdr` handles both cases and is
now ported to Rust (`src/builtins.rs:747`); the elisp definition it replaces is
gone (`src/prelude.rs:95`), and `nth` is again literally `Fcar (Fnthcdr …)`.

- **Bignum N.** `CHECK_INTEGER` accepts one, so `(nth (floor 1.5e+300) '(a))` is
  `nil`, where elisprs answered `(wrong-type-argument integerp 15000000…0240)`.
  A negative bignum returns LIST untouched.
- **Circular LIST.** Brent's tortoise, then the remaining count reduced modulo
  the distance the hare travelled since the last teleport. That distance is always
  a multiple of the true period — both pointers sit on the same cell when they
  meet — which is why the answer does not depend on the tortoise's schedule, and
  is the reason a faithful port did not need C's exact two-level countdown.

`(let ((l (number-sequence 0 6))) (setcdr (nthcdr 6 l) l) (car (nthcdr 300 l)))`
→ `6`; at 301 → `0`; with a 3-cell prefix and a bignum index → `3`. All Emacs's.

### R9-G. `split-string` ignored TRIM entirely — ✅ FIXED

Three divergences in one function, now a port of subr.el's `split-string`
including its `push-one` closure (`src/builtins.rs:2397`):

- **TRIM was never applied and never type-checked.**
  `(split-string "abc" "b" nil 97)` must be `(wrong-type-argument stringp 97)`.
- **The default SEPARATORS were Rust's `split_whitespace`**, which is
  Unicode-aware; subr.el's are the six ASCII characters in
  `split-string-default-separators`, which was also simply missing as a variable
  (`src/prelude.rs:29`). `(split-string "a\u{a0}b")` is ONE element in Emacs.
- **Reproducing the index walk reproduces its sharp edge:** a leading TRIM whose
  match runs past the end of the segment leaves `this-start > this-end`, and
  `substring` then signals — `(split-string "aXb" "X" nil "a.")` is
  `(args-out-of-range "aXb" 2 1)`, not `("a" "b")`.

### R9-H. Emacs's `[:class:]` names stopped at ASCII — ✅ MOSTLY FIXED

`(string-match "[[:alpha:]]" "Ü")` was nil where Emacs answers 0: the `regex`
crate's POSIX classes are ASCII-only and were being copied through verbatim.
Each class is now re-expressed as the Unicode property the Elisp manual's "Char
Classes" node names (`posix_class`, `src/regexp.rs:275`).

Measured over 72 codepoints × 17 classes × both `case-fold-search` settings
(2448 probes) against Emacs 30.2:

| class | before | after | | class | before | after |
|---|---|---|---|---|---|---|
| alpha | 59 | **0** | | punct | 62 | 28 |
| alnum | 61 | **0** | | word | 81 | 18 |
| cntrl | 2 | **0** | | space | 18 | 8 |
| blank | 10 | **0** | | upper | 24 | 3 |
| ascii | 1 | 1 | | lower | 26 | 4 |
| nonascii | 161 | 1 | | graph | 131 | 131 |
| multibyte | 168 | 1 | | print | 141 | 141 |
| unibyte | 233 | 1 | | **total** | **1064** | **337** |

What is closed is closed exactly; what is left is left for a stated reason, below.

### R9-I. Re-verified as already fixed in round 8

The task brief listed these as open; they were closed by round 8 and are
confirmed against Emacs 30.2 here rather than taken on trust.

- **Deep recursion.** `(cl-labels ((go (n acc) …)) (go 100 0))` → `5050` in both;
  at 3000 under a raised `max-lisp-eval-depth` → `4501500` in both; and
  `(condition-case e (letrec ((f (lambda () (funcall f)))) (funcall f)) (error e))`
  → `(excessive-lisp-nesting 1601)` in both. No abort.
- **`(type-of (symbol-function 'when))`** → `cons` in both, likewise `unless`.

### Still open after round 9

- ~~**`string-version-lessp`'s ORDERING**~~ — CLOSED by round 10's `filevercmp`
  port; this list was never updated. Re-measured in round 18:
  `(string-version-lessp "quote\"d" "  padded  ")` is `t` in both engines.
- ~~**`[:graph:]` and `[:print:]`**~~, ~~**`[:space:]`, `[:punct:]`, `[:word:]`**~~ and
  ~~**`[:upper:]`/`[:lower:]`**~~ -- CLOSED. `graph`/`print` are the union of the
  general categories Emacs keeps; `space`/`punct`/`word` are answered from the live
  syntax table at compile time (the standard table now carries characters.el's
  classification above U+00FF); `upper`/`lower` use the simple case mappings.
  Residue: characters assigned only in Unicode versions newer than the `regex`
  crate's tables, and the four byte-width classes under `case-fold-search`:
  `compile_cf` applies `(?i)` to the whole pattern, so the crate folds `U+017F`
  (ſ) into an ASCII class and Emacs does not.
- **`seq-mapn`'s argument-error order** — `(seq-mapn #'string-to-number "-4.5"
  (cons 2 10))` is `(wrong-type-argument stringp 45)` in Emacs and
  `(wrong-type-argument listp 10)` here: the two walk their sequences in a
  different order before the first bad element is reached.
- **`cl-rem` / `cl-floor` at the float boundary** — `(cl-rem 1.5e+300 (mod 1e-10 …))`
  is `-1.0e+INF` in Emacs and `(overflow-error)` here; `(cl-floor 4611686018427387903 0.5)`
  is `(9223372036854775806 0.0)` vs `(9223372036854775807 0.0)`. Both are one
  rounding step inside the `cl-truncate` chain, not a contract difference.
- **A closure prints the environment it captured, and Emacs prints `(t)`** —
  `(dotimes (i 3) … (lambda (x) (list x x)))` reports
  `#[(x) ((list x x)) ((i . 0) (counter . 0) (upper-bound . 3))]` where Emacs says
  `#[(x) ((list x x)) (t)]`. Two things at once: Emacs captures nothing here, and
  elisprs's `dotimes` leaks its OWN internal variable names (`counter`,
  `upper-bound`) into the visible environment. Closing it means pruning a
  closure's captured environment to the free variables of its body — substrate
  work in `compiler.rs`, not a prelude change.
- Unchanged from round 8, for the reasons already recorded there:
  reader-level backquote preservation, `setf`'s own gv expansion SHAPE,
  `hash-table-size`, `aset` on a string, and the warm-cache `make-symbol`
  re-intern.

---

## Round 10 — exact division with a divisor, argument order, filevercmp, non-finite floats

Every fix in this round was verified by byte-diffing stdout, stderr and exit
status against `emacs -Q --batch` 30.2 on the interpreter, with the bytecode
cache disabled, on a warm rkyv cache, and — for everything except the
non-finite-float items — on an AOT-compiled native executable.

- **`floor`/`ceiling`/`round`/`truncate` with a DIVISOR saturated to `i64`** —
  ✅ FIXED. `(floor 1.0e30 3)` answered `9223372036854775807`; Emacs says
  `333333333333333339961541612885`. With a float on either side the quotient
  went through `apply_rm(x / y) as i64`. Emacs divides *exactly* (every finite
  float is a dyadic rational), so rounding the `f64` quotient is not enough
  either — that yields `333333333333333316505293553664`. Both operands now
  convert to an exact fraction and reuse the bignum rounding division. The
  one-argument forms were already correct, which is what kept this quiet.
- **`+`/`-`/`*` with 3+ arguments skipped later arguments' side effects** —
  ✅ FIXED. They lowered to a chain of binary opcodes that folded as it
  evaluated, so `(let ((n 0)) (ignore-errors (* 1 t (setq n 9))) n)` left `n` at
  `0` where Emacs leaves `9`, and `(* 1 t (error "boom"))` reported
  `(wrong-type-argument number-or-marker-p t)` instead of `(error "boom")`.
- **A one-argument `+`/`*` skipped its type check** — ✅ FIXED. `(+ t)` answered
  `t`, `(+ "a")` answered `"a"`. The lone operand was emitted bare. It now goes
  through the n-ary builtin, which seeds its accumulator from the first argument
  rather than the identity, so the check happens *and* `(+ -0.0)` stays `-0.0`.
- **`string-version-lessp` was a byte comparison** — ✅ FIXED. It is gnulib
  `filevercmp`: `order()` sorts `~` first, then digits, then letters, then every
  other byte *after* the letters; `.`/`..`/leading-dot names are special-cased
  and file suffixes are cut before the first pass. `(string-version-lessp "a" " ")`
  was `nil` (Emacs: `t`), `(string-version-lessp "." "9")` was `nil` (Emacs: `t`).
  A 4,000-pair differential corpus went from **1,985 divergences to 0**.
- **`string-to-number` rejected the non-finite float syntax** — ✅ FIXED.
  `(string-to-number "1.0e+INF")` silently answered the finite `1.0`, so any
  float round-tripped through `number-to-string` lost its infinity.
- **NaN payloads were discarded by the reader and the printer** — ✅ FIXED.
  Emacs stores a token's leading integer in the NaN's significand and prints it
  back, so `3.7e+NaN` reads and prints as `3.0e+NaN`; everything collapsed to
  `0.0e+NaN`. The reader also matched only a lowercase `e`, so `1.0E+INF` read
  back as a *symbol*.
- **`/` and `mod` flattened the sign of a NaN operand** — ✅ FIXED. Both
  unconditionally `abs()`ed a NaN result to hide the hardware-dependent sign of a
  NaN the operation *invents* (`(/ 0.0 0.0)`). That also destroyed the sign of a
  NaN merely passing through, which IEEE propagates unchanged on every ISA:
  `(/ -0.0e+NaN -1)` is `-0.0e+NaN` in Emacs. Only invented NaNs are
  canonicalized now.
- **Short-circuiting cl-seq searches rejected improper lists** — ✅ FIXED.
  `cl-position`, `cl-find`, `cl-position-if` and `cl-find-if` normalized through
  `(append SEQ nil)`, which signals `listp` up front, so `(cl-position 1 (cons 1
  t))` errored where Emacs answers `0`. They walk the list in place now, which
  also preserves the signal for a search that really does run off the end
  (`(cl-find 9 (cons 1 t))`).
- **`--aot-exe` could not link on macOS** — ✅ FIXED. The link line omitted
  `-framework IOKit`, which `sysinfo` needs, so every standalone AOT build died
  with "symbol(s) not found for architecture arm64" and the native path could not
  be exercised at all.

## Round 11 — the AOT path exited 0 in silence, and the standard syntax table

### R11-A. Every uncaught elisp error vanished on the AOT path — ✅ FIXED

An elisp error never becomes a fusevm `VMResult::Error`. `host::abort`
(`src/host.rs`) parks the message in the thread-local host error slot and winds
`vm.ip` past the last op, so the VM terminates exactly the way a program that ran
off the end does. `host::run_chunk` copes by reading that slot right after
`vm.run()`; fusevm's AOT driver (`fusevm_aot_run_embedded`) lives in fusevm,
cannot know about the slot, and mapped the clean termination to **exit 0**.

```text
$ cat r.el
(error "boom")
$ emacs --batch -l r.el ; echo "exit=$?"     # ground truth
boom
exit=255
$ elisp r.el ; echo "exit=$?"                # interpreter
error: boom
exit=1
$ elisp --aot-exe r.el -o r.bin && ./r.bin ; echo "exit=$?"
exit=0                                       # 0 bytes stdout, 0 bytes stderr
```

Exit 0 with empty stdout *and* empty stderr is byte-identical to a successful run
of a program that prints nothing, so no caller could detect the failure. It hit
every uncaught error — `(error …)`, `void-function`, `arith-error` — not some
narrow corner.

`elisprs_aot_finish` (`src/aot_runtime.rs`) now reads the slot after the run and
reports it with the interpreted driver's exact message and status, so both paths
fail identically (`error: boom`, exit 1). A *handled* error (`condition-case`,
`ignore-errors`) is consumed by the nested `run_chunk` and correctly leaves the
slot empty, so it still exits 0.

This is what the round-10 note called "an AOT executable whose constants are not
reconstructible exits 0 printing nothing". That diagnosis was wrong: the form it
named — `(princ (format "a %s\n" (string-to-number (number-to-string
-1.0e+INF))))` — builds, runs and prints `a -1.0e+INF` correctly on the
*unmodified* pre-round-11 tree. The silence was the error path, not constants.

### R11-B. A closure lost its printed source through the heap image — ✅ FIXED

There *was* a real reification gap, but a different and narrower one, and it was
not AOT-only. `SerObj::Closure` carried the compiled body chunk, the params and
the captured environment, but not `ClosureSrc` — the arglist as written and the
body forms — and `import_heap_image` rebuilt every closure with
`ClosureSrc::default()`. The closure still *ran*; it just printed empty.

That made it a silent wrong answer on the **default** path: the rkyv script cache
uses the same image, so every run of a script after the first was affected.

```text
;;; -*- lexical-binding: t -*-
(princ (prin1-to-string (lambda (x) (* x 2))))

  emacs --batch    #[(x) ((* x 2)) (t)]
  elisp, cold      #[(x) ((* x 2)) (t)]
  elisp, warm      #[nil () (t)]          <- source gone
  --aot-exe        #[nil () (t)]
```

`SerObj::Closure` now carries `arglist` + `src_body`, and
`cache::SHARD_FORMAT_VERSION` goes 5 -> 6 so caches already written to disk are
rejected by the header check rather than decoded. The bump is required: bincode
reads fields positionally and ignores `#[serde(default)]`, so a v5 closure decoded
with the v6 struct runs off the end of the object (measured: `io error: unexpected
end of file`), and one in the middle of an image can over-read a following object
and still produce a plausible, wrong heap. All four paths now print what Emacs
prints, byte for byte.

### R11-C. The standard syntax table classed the control characters wrong — ✅ FIXED

`--init-standard-syntax-table--` made C0 controls and DEL *punctuation* and made
`?\n` and `?\r` *whitespace*. Emacs 30.2 makes controls and DEL symbol
constituents, newline comment-end, and leaves CR a symbol constituent:

| char | Emacs 30.2 | was |
|---|---|---|
| 0–8, 11, 14–31, 127 | `95` (`_`) | `46` (`.`) |
| `?\n` (10) | `62` (`>`) | `32` (whitespace) |
| `?\r` (13) | `95` (`_`) | `32` (whitespace) |

`(char-syntax C)` now agrees with Emacs across 0–32, 127 and 160.

### R11-D. `\s-` matched a newline — ✅ FIXED

Downstream of R11-C, and independently wrong: `src/regexp.rs` translated `\s-` to
the `regex` crate's `\s`, which matches `\n`, `\r` and `\v`. Emacs reads the
syntax table, where none of those three are whitespace, so `\s-` silently matched
across line boundaries. It now translates to the standard table's whitespace set
`[\t\x0C\x{A0} ]` (and `\S-` to its complement). Verified against Emacs 30.2 for
`\n \r \v \t \f` space, U+00A0 and a letter, in both polarities.

### Re-verified as already fixed

- **`(assoc-string nil LIST)`** — both `nil` now.
- **A closure prints the environment it captured** — `(lambda (x) x)` is
  `#[(x) (x) (t)]` and `(let ((n 5)) (lambda () n))` is `#[nil (n) ((n . 5))]`
  under both. The round-10 report compared a file *without* a
  `lexical-binding` cookie, where Emacs 30 uses dynamic binding.

### Still open after round 11

- ~~**An empty-name uninterned symbol prints over-escaped**~~ — CLOSED; this list
  was never updated. Re-measured in round 18:
  `(prin1-to-string (make-symbol ""))` is `"##"` in both engines.

## Round 12 — a subr's arity is checked before its arguments run

### R12-A. A fixed-arity subr's arity was checked after its arguments were evaluated — ✅ FIXED

Carried over from round 11. `compile_call` emitted the argument expressions ahead
of the `CALL` extension op and arity was enforced in `call_function`, by which
point every argument had already run:

| form | Emacs 30.2 | was |
|---|---|---|
| `(let ((n 0)) (ignore-errors (nth 1 t (setq n 9))) n)` | `0` | `9` |
| `(let ((x 0) (y 0)) (ignore-errors (car (setq x 1) (setq y 2))) (list x y))` | `(0 0)` | `(1 2)` |
| `(let ((n 0)) (ignore-errors (cons (setq n 1))) n)` | `0` | `1` |
| `(let ((n 0)) (ignore-errors (point (setq n 3))) n)` | `0` | `3` |
| `(condition-case e (car (error "inner") 2) (error e))` | `(wrong-number-of-arguments car 2)` | `(error "inner")` |

That last row is the sharpest one: the arity error is raised so early that an
argument which would itself signal never gets the chance to.

**The rule is narrower than "arity is checked first", and round 11's prescription
for closing it was wrong on both halves.** Measured against `GNU Emacs 30.2`:

- It holds for **subrs only**. `eval_sub` reads `XSUBR (fun)->max_args` and
  signals straight from the argument-count switch; a closure instead reaches
  `funcall_lambda` only after its arguments have been evaluated into a vector. So
  with `(defun f1 (a) a)`, `(f1 (setq x 1) (setq y 2))` leaves `x` and `y` set to
  `1` and `2` — **in Emacs too**. A guard that fired for closures would be a new
  bug, not a fix.
- The verdict has to be taken at **run time**, not compile time. Round 11
  proposed emitting the check "only for the calls a static read can already see
  are wrong". That misses the cases where the callee is not statically visible at
  all, and those are real:

  | form | Emacs 30.2 |
  |---|---|
  | `(let ((x 0) (y 0)) (fset 'myfn (symbol-function 'car)) (ignore-errors (myfn (setq x 1) (setq y 2))) (list x y))` | `(0 0)` |
  | `(progn (fset 'myfn (symbol-function 'car)) (condition-case e (myfn 1 2) (error e)))` | `(wrong-number-of-arguments myfn 2)` |
  | `(let ((x 0) (y 0)) (defalias 'mycar 'car) (ignore-errors (mycar (setq x 1) (setq y 2))) (list x y))` | `(0 0)` |

  `myfn` and `mycar` name nothing when the call compiles. Note also that the
  error names the symbol **as the caller wrote it** — `myfn`, not `car` — which
  elisprs already got right.

  The redefinition has to keep working in the other direction as well: pointing
  `car` at a two-argument lambda makes `(car 1 2)` legal, and Emacs then
  evaluates both arguments —
  `(let ((x 0) (y 0)) (fset 'car (lambda (a b) (list 'mycar a b))) (let ((r (car (setq x 1) (setq y 2)))) (list r x y)))`
  is `((mycar 1 2) 1 2)`.

**The fix.** A `CHECK_ARITY` extension op (`ops::CHECK_ARITY`, id 11) is emitted
ahead of the argument code; it pops the head symbol, resolves the live function
cell through the same alias chain `resolve_function` walks, and signals only when
that cell holds a subr whose arity rejects the count. A closure, a macro or an
empty cell falls straight through, so the argument code runs exactly as before.
Because the resolution happens in the op and not in the compiler, `fset` and
`defalias` between compile and call are honoured either way.

`ElispHost::fn_kind` → `FnKind` is the shared probe, used by the compiler and the
op so the two can never disagree about what counts as a subr. It is deliberately
cheaper than `resolve_function`: it clones no closure body, parameter list or
captured environment on the path it exists to wave through.

The compiler decides only whether emitting the op can ever pay, which keeps it
off the two shapes that make up almost every call: a symbol that already names a
subr accepting the count, and a symbol that already names a closure. It is
emitted when the call is already wrong against the live cell, when the symbol
names nothing yet, and when `fset` has already pointed the symbol at a subr once
(see R12-B). Verified from `--dump-bytecode`: a loop over `cons`, `car`, `1+` and
`<` emits extension ops `{0, 1, 2, 3}` and no `11` at all.

An AOP intercept fronts the callee, so the underlying subr's arity is not the
arity being called; the op leaves those to `CALL`.

`cache::SHARD_FORMAT_VERSION` 6 → 7. No serialized struct changed shape, which is
exactly why the bump was needed: a v6 shard still decodes cleanly, but a v6 chunk
carries no guard, so a warm cache would have gone on serving the old behaviour.
Measured — the pre-fix binary warms the cache under schema key
`0.1.8-4442f3f3fc…` and prints `x=1 y=2`; the new binary reads that same file,
rejects the shard at `header_ok` (which compares `format_version`), recompiles,
and prints `x=0 y=0`. The schema key is identical across the two, so it would not
have invalidated anything on its own.

All four paths check out — interpreter cold, cache-warm, `--aot-exe` with the
error caught, and `--aot-exe` with it uncaught (which still reports and exits 1
rather than the silent 0 that path used to give) — each byte-identical to
`emacs --batch`.

Covered by `tests/parity_subr_arity_before_args.rs` (12 tests, two of them added
by R12-B). Seven of its cases fail against the pre-fix binary; the rest are the
regression guards for closures, `fset` widening and `funcall`, which passed
before and still do.

### R12-B. The generator could not express the bug — harness widened, then a second gap fell out

Worth recording on its own, because the clean number was meaningless.
`scripts/fuzz/gen.el` emitted **no wrong-arity calls at all** — `grep -c` for one
was `0`, and every `setq` in the file was the PRNG's own plumbing or a loop
counter. Round 11's `1500/1500` therefore said nothing about R12-A: *when* the
arity is checked is invisible in both the value and the signalled error, which
already agreed, so the only observable is a side effect in an argument, and no
generated form had one.

`fz-arity-form` now emits `(let ((n 0)) (ignore-errors (SUBR … (setq n 9))) n)`
in four flavours — the subr called directly, through `defalias`, through `fset`,
and a closure control that must still return `9`. It is reached from `fz-expr`
(6%), not from `fz-control`, where it was buried behind enough preceding clauses
to land once in 1500. The indirections always go on `fzwa`, never on a real subr:
`(fset 'car …)` would leak into every later form in the corpus.

Reach on seed 1 / 1500 forms: 80 arity forms — 33 direct, 14 `defalias`, 7
`fset`, 26 closure controls — and the same corpus scores **44/1500 divergences
against the pre-fix binary**.

Against the R12-A fix it still reported **7/1500**, all one shape:

```elisp
(let ((n 0)) (defalias 'fzwa 'cons)          ; an earlier form; fzwa := a 2-arg subr
  …)
(let ((n 0)) (defalias 'fzwa 'cdr)           ; this form retargets it narrower
  (ignore-errors (fzwa 1 (setq n 9))) n)     ; Emacs 0, was 9
```

When that call compiled, `fzwa` still named `cons`, which accepts two arguments,
so no guard was emitted; the `defalias` narrowing it to `cdr` runs inside the
same form, after compilation. The unit tests missed it because `reset_host` gives
each one a fresh host where `fzwa` names nothing.

Closed by `ElispHost::subr_aliased`: the `fset` subr records any symbol it points
at a subr, and calls to a recorded symbol always carry the guard. Only the `fset`
subr records — `defun` lowers to the `FSET` op and `defsubr` installs the
builtins, so neither `car` nor an ordinary user function ever enters the set, and
the hot path stays guard-free. Retargeting a recorded symbol back at a *lambda*
correctly goes back to evaluating the arguments:
`(progn (fset 'fzwa (symbol-function 'car)) (let ((n 0)) (fset 'fzwa (lambda (a b) (list a b))) (list (fzwa (setq n 9) 2) n)))`
is `((9 2) 9)` under both.

The widened corpus is now **1500/1500**.

### Still open after round 12

- **A void function's arguments are still evaluated** — the same
  resolve-before-evaluate ordering, one step earlier in `eval_sub`:
  `(let ((x 0)) (ignore-errors (nosuchfn (setq x 1))) x)` is `0` in Emacs and `1`
  here. Both engines signal `(void-function nosuchfn)`; only the argument's side
  effect differs. `CHECK_ARITY` deliberately does not cover it — an empty
  function cell also reaches the inline Rust FFI fallback in `call_function`, so
  signalling early here would have to be reconciled with that first.
- **A wrong-arity call to a *closure* names the symbol, not the closure** —
  `(progn (defun f1 (a) a) (condition-case e (f1 1 2) (error e)))` is
  `(wrong-number-of-arguments #[(a) (a) nil] 2)` in Emacs and
  `(wrong-number-of-arguments f1 2)` here. Only the first datum differs, and only
  for closures — the subr rows above are already right. Unrelated to the argument
  ordering fixed in R12-A; it is `call_function` passing the callee as written
  where Emacs passes the resolved closure.
- **Special forms and macros do not check arity at all** — `(eval '(setq zz) t)`
  and `(eval '(if) t)` are `(wrong-number-of-arguments setq 1)` and
  `(wrong-number-of-arguments if 0)` in Emacs, and both `nil` here;
  `(defmacro m1 (a) a)` then `(eval '(m1 1 2) t)` is
  `(wrong-number-of-arguments #[(a) (a) nil] 2)` in Emacs and
  `(error "wrong-number-of-arguments")` here. `compile_call` dispatches the
  special forms by name and never counts their operands.
- **A symbol that named a *closure* when it compiled, then retargeted by `fset`
  at a subr that rejects the count, still evaluates its arguments** — the one
  shape `CHECK_ARITY` is still not emitted for. R12-B closed the subr→subr half
  of this (a symbol that has ever named a subr is recorded and always guarded);
  the closure→subr half would need every call to a user function to carry the
  guard, which is most calls in most programs. Not reproduced by the fuzzer —
  `fz-arity-form` only installs subrs on `fzwa`.

---

## Round 14 — a guard against silent identifier collisions, and a `kill-buffer` panic

### The identifier-collision audit — clean, and now enforced

Two sibling fusevm frontends shipped a defect that nothing caught: `scalars` had
`MAKE_ORDERING` and `MAKE_QUEUE` both assigned 754, and `phplang` had
`INDEX_ISSET` colliding with `LIST_ELEM_GET` at 105. Both arrived through a
merge — two branches each appending a registration to a different part of a file
merge with no conflict marker, and the collision exists only in the result.

elisprs has two such namespaces:

| namespace | where | what a duplicate does |
| --- | --- | --- |
| extension-op IDs | `host::ops`, hand-assigned `u16` | the later `ext_dispatch` arm is dead code; `rustc` emits only an `unreachable_patterns` warning |
| subr names | `builtins::install` + `intercepts`, 340 registrations | `defsubr` ends in `set_function`, so the last registration silently replaces the first |

**Audit result: no collisions.** The 12 `ops::*` constants are `0..=11` with no
repeats, each dispatched by exactly one `match` arm, and no subr name is
registered twice.

`tests/registration_ids_unique.rs` now reads both sets out of the source text —
the only place they exist as a *set*, since `ops::*` are separate constants with
no registry and `defsubr` keeps no record of what it replaced — and fails on a
duplicate ID, a duplicate constant name, an op with anything other than one
dispatch arm, or a repeated subr name.

The guard was verified by reintroducing both collision shapes and reverting
them. With `CHECK_ARITY` moved from 11 to 9 and a second `s("length", …)`
appended:

```
test extension_op_ids_are_unique ... FAILED
test subr_names_are_registered_once ... FAILED

extension-op IDs collide; the later arm in ext_dispatch is dead code:
  id 9: ops::MAKE_CLOSURE (host.rs:132), ops::CHECK_ARITY (host.rs:134)

a subr is registered more than once; only the last registration survives:
  "length": builtins.rs:7100, builtins.rs:7243
```

Both are real breakage, and both are silent without the guard: `cargo build`
reported one `unreachable_patterns` warning for the op clash and *nothing* for
the subr clash, and the built binary failed at startup with
`prelude form failed: void-function: cadr` — a diagnostic that names neither
`length` nor the duplicate registration.

## Round 13 — the propertized-string read syntax, cl-seq's `*-if` contract, and nil's two spellings

Sources this round: `scripts/fuzz_parity.sh` at two fresh seeds (777 × 3,000
forms and 424242 × 5,000 forms, depth 4–5), hand-built probe corpora, and a
*self-consistency* sweep — call every bound function once with a literal `nil`
and once with `(= 5 42)` and report any pair of answers that differs. The last
one needs no reference Emacs at all and found the widest class below.

- **`#("TEXT" START END PLIST …)` read as a bare string** — ✅ FIXED
  (`src/reader.rs:170`, `src/reader.rs:573`). The reader consumed the intervals
  and threw them away, so `(read "#(\"foo\" 0 3 (a 1))")` answered `"foo"` where
  Emacs answers `#("foo" 0 3 (a 1))`, and `(get-text-property 0 'a …)` was `nil`.
  It is lread.c's `#(` arm now: read the string, then read triples until `)`,
  applying each with `Fset_text_properties`. That brings textprop.c's contract
  with it — `validate_interval_range` swaps an inverted range before the bounds
  check and reports the *swapped* pair (`#("foo" 2 1 (a 1))` → `#("foo" 1 2 (a
  1))`, `#("foo" -1 3 …)` → `(args-out-of-range -1 3)`), a bound that is not an
  integer or marker is `(wrong-type-argument integer-or-marker-p 3.5)`, and
  `validate_plist` signals `(error "Odd length text property list")` for an
  odd-length list and wraps a non-list as the single pair `(PLIST nil)`
  (`#("foo" 0 3 5)` → `#("foo" 0 3 (5 nil))`). A later triple *sets* rather than
  merges, so `#("foo" 0 3 (a 1) 0 1 (b 2))` reads as
  `#("foo" 0 1 (b 2) 1 3 (a 1))`. Both diagnostics are lread.c's own text:
  a non-string first element (`#()`, `#(1 2 3)`) is `(invalid-read-syntax "#")`
  and a trailing group of one or two elements is
  `(invalid-read-syntax "Invalid string property list")`.
- **Error DATA lost a string's text properties** — ✅ FIXED, as a consequence of
  the above. `make_error_object` (`src/host.rs:3617`) rebuilds a condition's DATA
  by *re-reading* the rendered message, so a reader that could not read `#(…)`
  produced data whose offending value had been stripped:
  `(car (propertize "foo" 'a 1))` was `(wrong-type-argument listp "foo")` against
  Emacs's `(wrong-type-argument listp #("foo" 0 3 (a 1)))`. Same for
  `(elt (propertize "abc" 'a 1) 9)` and `(aref (vector (propertize "foo" 'a 1)) 5)`.
  This is what the fuzzer surfaced at seed 777; the reader was the root.
- **A nil PREDICATE crashed every cl-seq `*-if` function** — ✅ FIXED
  (`src/prelude.rs:460` `cl--if-test`, and its 16 call sites). cl-seq.el has no
  `*-if` loop of its own: `cl-find-if` is `(apply #'cl-find nil SEQ :if PRED
  KEYS)`, and `cl--check-test-nokey`'s cond only calls `cl-if` when it is
  non-nil, falling through to `(eql ITEM X)` — with the nil ITEM the wrapper
  passed — when it is not. So a nil predicate matches the *nil elements*:
  `(cl-position-if nil '(1 nil 2))` is `1`, `(cl-count-if nil '(1 nil 2 nil))` is
  `2`, `(cl-member-if nil '(1 nil 2))` is `(nil 2)`. elisprs funcalled it and
  answered `(void-function nil)` in all of `cl-position-if`, `cl-find-if`,
  `cl-count-if`, `cl-member-if`, `cl-assoc-if`, `cl-rassoc-if`,
  `cl-substitute-if` and every `-if-not` sibling. `:if-not` takes the same route
  (`cl--parsing-keywords` moves its value into `cl-if`, so a nil there also
  leaves both unset) — which is why `(cl-position-if-not nil '(1 nil 2))` is also
  `1` and not `0`. `cl-remove-if` already had the fallback, with a comment
  naming this exact rule; the rest did not.
- **`cl-subst-if` / `cl-subst-if-not` / `cl-nsubst-if` / `cl-nsubst-if-not` /
  `cl-nsublis` were void** — ✅ FIXED (`src/prelude.rs:597`). Added as cl-seq.el
  defines them: `cl-sublis` over the one-entry alist `((nil . NEW))` with the
  predicate as `:if` / `:if-not`. That is why a nil predicate replaces the list's
  own terminating nil — `(cl-subst-if 9 nil '(1 nil 2))` is `(1 9 2 . 9)` — and
  why a real predicate matches cons nodes too, so
  `(cl-subst-if-not 9 #'numberp '(1 nil 2))` collapses to `9`. `cl-sublis` now
  reads `:if` / `:if-not` alongside `:test` / `:test-not` / `:key`.
- **`nil` has two spellings on the VM and half the runtime knew one** — ✅ FIXED
  (`src/host.rs:3763` `el_nil`, `src/host.rs:982` `list_vec`,
  `src/host.rs:960` `sym_name`, `src/host.rs:1245`/`1271` the value cells,
  `src/builtins.rs:671` `length`, `src/builtins.rs:4896` `bare-symbol-p`). A
  literal `nil` compiles to fusevm `Undef`; every op that answers a boolean —
  the comparisons the compiler lowers `<`/`=`/`>` to — answers
  `Value::Bool(false)`. Both are elisp's one `nil`, and treating only `Undef` as
  the empty list made `(length (= 5 42))` signal
  `(wrong-type-argument sequencep nil)`: an error naming the very value it
  refused to recognise. Emacs answers `0`. The same gap hit `reverse`, `mapcar`,
  `mapc`, `mapcan`, `mapconcat`, `sort`, `apply`, `butlast`, `nbutlast`,
  `delete-dups`, `string-join`, `seq-empty-p`, `cl-list-length`, `copy-alist`,
  `symbol-name`, `symbol-value`, `default-toplevel-value`, `run-hooks`,
  `run-hook-with-args`, `bare-symbol-p` and `assoc-string` — the last of which is
  the round-10 open item "`(assoc-string nil LIST)` is `nil` in Emacs and
  `(wrong-type-argument symbolp nil)` here", whose real trigger was a *computed*
  nil, not a literal one. The self-consistency sweep now reports 0 functions
  whose answer depends on which spelling it is handed.
- **The syntax tables were each other's** — ✅ FIXED (`src/prelude.rs:7327`,
  `src/prelude.rs:7503`). Round 11's R11-C read `(char-syntax C)` in the batch
  `*scratch*` buffer and wrote those answers into `standard-syntax-table`. The
  two are different tables, and the differential says so:

  ```
  $ emacs -Q --batch --eval '(prin1 (list (char-syntax 1) (char-syntax ?\n) (char-syntax ?\r) (char-syntax 127) (char-syntax ?\;)))'
  (95 62 95 95 60)
  $ emacs -Q --batch --eval '(with-syntax-table (standard-syntax-table) (prin1 (list (char-syntax 1) (char-syntax ?\n) (char-syntax ?\r) (char-syntax 127) (char-syntax ?\;))))'
  (46 32 32 46 46)
  ```

  The first list is `lisp-interaction-mode`'s table — `emacs -Q --batch` starts
  in `*scratch*`, and `initial-major-mode` puts it in that mode. The second is
  syntax.c `init_syntax_once`'s, which is what `standard-syntax-table` must
  return. R11-C moved the first list's values into the second table: it took
  `(char-syntax C)` from 75 wrong characters to 16 and `standard-syntax-table`
  from 28 wrong to 31. The root cause is one table short, not one table wrong —
  `standard-syntax-table` is restored to syntax.c's, and the *initial buffer*
  now gets `emacs-lisp-mode-syntax-table`, which the prelude already built.
  Measured over all 256 characters of `(char-syntax C)` and of
  `(with-syntax-table (standard-syntax-table) (char-syntax C))`:

  | table | base | after round 11 | now |
  |---|---|---|---|
  | current buffer | 75 wrong | 16 wrong | **0** |
  | `standard-syntax-table` | 28 wrong | 31 wrong | **0** |

  R11-D's `\s-` result is unaffected — it is a fixed character set in
  `src/regexp.rs`, not a table read — and still matches Emacs for
  `\n \r \v \t \f`, space, U+00A0 and a letter in both polarities.
- **`standard-syntax-table` called the whole Latin-1 supplement word** — ✅ FIXED
  (`src/prelude.rs:7347`), and the 28 wrong characters in the table above are
  these. syntax.c defaults every character at or above U+0080 to word and
  lisp/international/characters.el's Latin-1 block then reclassifies the
  punctuation and the symbols, so `(char-syntax ?¡)` is `?.` (46) and
  `(char-syntax ?±)` is `?_` (95) in Emacs where both were `?w` (119) here. It is
  carried as data, not as a rule: the classification is not re-derivable from
  Unicode's general categories — U+00A5 YEN SIGN keeps word syntax while
  U+00A2–U+00A4 (the same `Sc` category) do not, and U+00B2/B3/B9 keep it while
  U+00BC–U+00BE (the same `No` category) do not.

### Still open after round 13

- **fusevm's block JIT coerces `t` in arithmetic** — SUBSTRATE, not fixable in
  elisprs. Once a block has been JIT-compiled, `(- t)` answers `-1`, `(+ t 1)`
  answers `2`, `(* t 2)` answers `2` and `(1+ t)` answers `2`, where Emacs
  signals `(wrong-type-argument number-or-marker-p t)` every time. It reproduces
  from the second evaluation of the same form:

  ```
  $ cat neg.el
  (princ (format "1: %S\n" (condition-case e (- t) (error e))))
  (princ (format "2: %S\n" (condition-case e (- t) (error e))))
  $ emacs -Q --batch -l neg.el
  1: (wrong-type-argument number-or-marker-p t)
  2: (wrong-type-argument number-or-marker-p t)
  $ elisp neg.el
  1: (wrong-type-argument number-or-marker-p t)
  2: -1
  ```

  The interpreter is correct (run 1); the JIT is not. The cause is in the
  vendored crate: `fusevm-0.17.0/src/vm.rs:1010` and `src/jit.rs:5971` classify
  `Value::Bool` as an `Int` slot (`*b as i64`) when they decide whether native
  code may run, so `slots_all_numeric` stays true for a frame holding `t` and
  the compiled trace does integer arithmetic on it. A `Value::Str` or a
  `Value::Obj` correctly blocks the trace, which is why `(- "a")` and `(- 'sym)`
  keep signalling. Strict numeric mode (a `NumericHook` installed) must not treat
  `Bool` as numeric; that is a one-line change in fusevm, and elisprs must not
  make it. The host-side alternatives are both unacceptable: stop lowering
  arithmetic to native ops (surrenders the JIT on the hot path) or stop
  representing `t` as `Value::Bool` (a 70-site change that also has to re-wrap
  every comparison result the VM produces).
- ~~**`kill-buffer` can leave point past the buffer end, and the next
  `buffer-substring` panics.**~~ — ✅ FIXED (R14-A). The repro was
  `(progn (insert "hello") (kill-buffer) (buffer-substring (point-min) (point)))`:
  `kill_buffer` cleared the slot's text but left `point`/`begv`/`zv` at 6, and
  when the killed buffer was the last live one its `.unwrap_or(0)` left that dead
  slot *current*, so `buffer_substring_core` sliced `text[..5]` of a zero-length
  vector and aborted the process. Two ports close it: the killed slot's positions
  go back to BEG (`reset_buffer`: `b->pt = BEG; b->begv = BEG; b->zv = BEG;`),
  and the successor follows `Fkill_buffer`'s `Fset_buffer (Fother_buffer (…))`,
  whose tail is `get-scratch-buffer-create` — "If no other buffer exists, return
  the buffer `*scratch*' (creating it if necessary)". A dead buffer can no longer
  be current.

  ```
  $ emacs -Q --batch --eval '(progn (insert "hello") (kill-buffer) (prin1 (list (point) (point-min) (point-max) (buffer-substring (point-min) (point)))))'
  (1 1 1 "")
  $ elisp -e '(progn (insert "hello") (kill-buffer) (prin1 (list (point) (point-min) (point-max) (buffer-substring (point-min) (point)))))'
  (1 1 1 "")
  ```

  (`(buffer-name)` is `"*Messages*"` in Emacs and `"*scratch*"` here — elisprs
  models neither `*Messages*` nor ` *Minibuf-0*`, so its `other-buffer` reaches
  the `*scratch*` fallback one step earlier. Recorded below.)
- ~~**`set-buffer` collapsed three distinct Emacs failures into one message.**~~
  — ✅ FIXED (R14-A), alongside the above, by porting `Fget_buffer` /
  `Fset_buffer` / `nsberror` (`src/buffer.c`). `Fget_buffer` returns a buffer
  object unchanged whether or not it is live and `CHECK_STRING`s anything else,
  so the three cases separate:

  | form | Emacs 30.2 | elisprs before |
  | --- | --- | --- |
  | `(get-buffer <killed>)` | `#<killed buffer>` | `nil` |
  | `(get-buffer 5)` | `(wrong-type-argument stringp 5)` | `nil` |
  | `(set-buffer 5)` | `(wrong-type-argument stringp 5)` | `(error "No buffer named 5")` |
  | `(set-buffer "nope")` | `(error "No buffer named nope")` | `(error "No buffer named \"nope\"")` |
  | `(set-buffer <killed>)` | `(error "Selecting deleted buffer")` | `(error "No buffer named #<killed buffer>")` |
- **`(seq-elt (cons 1 2) 5)`** is `(wrong-type-argument listp 2)` in Emacs and
  `(wrong-type-argument listp (1 . 2))` here — but *only* because Emacs's seq.el
  is byte-compiled and the `Belt` bytecode has an inline cons walk whose final
  `CAR` names the tail, while `Felt` (what interpreted code and elisprs both run)
  is `Fcar (Fnthcdr …)` and `nthcdr_impl` names the whole list. Interpreted
  Emacs agrees with elisprs: `(elt (cons 1 2) 5)` is
  `(wrong-type-argument listp (1 . 2))` on both. Same root as the arity item
  above — elisprs has no "this callee was byte-compiled" distinction.
- ~~**`\s_`, `\s<` and `\s>` do not read the syntax table.**~~ — ✅ FIXED
  (R14-C), and `\w`/`\W` with them. `ElispHost::syntax_class_ranges` answers
  "which characters are in class C" for the *current* table, and
  `regexp::translate_with` compiles `\sC`/`\SC`/`\w`/`\W` into an explicit
  character class from it. Answering for the whole character space at compile
  time is cheap because a `CharTable` stores runs, so the breakpoints of the
  table and of every table in its parent chain bound each place the answer can
  change — no 4M-character walk.

  ```
  $ emacs -Q --batch --eval '(prin1 (list (string-match "\\s_" "-") (string-match "\\s<" ";") (string-match "\\s>" "\n")))'
  (0 0 0)
  $ elisp -e '(prin1 (list (string-match "\\s_" "-") (string-match "\\s<" ";") (string-match "\\s>" "\n")))'
  (0 0 0)
  ```

  Two things fell out of it. `\w` was the regex crate's `[0-9A-Za-z_]` and is
  really `SYNTAX (c) == Sword` (`regex-emacs.c`), so `(string-match "\\w" "_")`
  answered `0` where Emacs answers `nil` — `_` is a symbol constituent under any
  lisp-mode table. And the emitted class needs `(?-i:…)`: `case-fold-search` is
  `t` by default, and its `(?i)` made `(progn (modify-syntax-entry ?a "_")
  (string-match "\\sw" "a"))` answer `0` by folding `a` onto the class's `A-Z`
  run, where Emacs answers `nil`. Emacs never case-folds a syntax class.
- **A wrong-arity call to a *closure* named the symbol** — ✅ FIXED (R14-B).
  `funcall_lambda` signals with `fun`, what indirection landed on; only
  `eval_sub`'s subr branch signals with `original_fun`. elisprs passed the
  designator in both branches.

  ```
  $ emacs -Q --batch --eval '(progn (defun f1 (a) a) (prin1 (condition-case e (f1 1 2) (error e))))'
  (wrong-number-of-arguments #[(a) (a) (t)] 2)
  $ elisp -e '(progn (defun f1 (a) a) (prin1 (condition-case e (f1 1 2) (error e))))'
  (wrong-number-of-arguments #[(a) (a) (t)] 2)
  ```

  The subr rows are unchanged and pinned: `(car 1 2)` is still
  `(wrong-number-of-arguments car 2)` and the applied subr is still
  `#<subr car>`.
- **A closure still prints the environment it captured** — round 11's
  "Re-verified as already fixed" is wrong, and the fuzzer found it again at seed
  777 (form #1591). The re-verification used `(lambda (x) x)` with nothing in
  scope to capture, which cannot show the bug. With an enclosing binding:

  ```
  $ cat c.el
  (princ (format "%S\n" (let ((q 5)) (condition-case e (funcall (lambda (x) (list x x)) 1 2) (error e)))))
  $ emacs -Q --batch -l c.el
  (wrong-number-of-arguments #[(x) ((list x x)) nil] 2)
  $ elisp c.el
  (wrong-number-of-arguments #[(x) ((list x x)) ((q . 5))] 2)
  ```

  (and `(t)` on the Emacs side when the same form is run through
  `(eval FORM t)` rather than loaded from a file without a `lexical-binding`
  cookie — elisprs prints `((q . 5))` either way). Emacs prunes a closure's
  captured environment to the free variables of its BODY; `(lambda (x) (list x
  x))` has none, so it captures nothing. elisprs keeps every binding that was in
  scope.

  Round 13 read the actual pruner and the substrate requirement is larger than
  "a free-variable analysis in `compiler.rs`". Emacs 30 does this in
  `cconv-make-interpreted-closure` (`lisp/emacs-lisp/cconv.el`), and the
  analysis is not run on the source — the function **macroexpands the lambda
  first** and stores the *expanded* body in the closure:

  ```lisp
  (let* ((form `#'(lambda ,args ,iform . ,body))
         (expanded-form (let ((lexical-binding t) …)
                          (macroexpand-all form macroexpand-all-environment)))
         (expanded-fun-body (pcase expanded-form
                              (`#'(lambda ,_args ,_iform . ,newbody) newbody)
                              (_ body)))
         (fvs (cconv-fv expanded-form lexvars dynvars))
         (newenv (nconc (mapcar (lambda (fv) (assq fv env)) (car fvs)) (cdr fvs))))
    (make-interpreted-closure args expanded-fun-body (or newenv '(t)) …))
  ```

  That is directly observable, and elisprs diverges on the body as well as on
  the environment — `macroexp--expand-all` unfolds `(funcall (lambda () X))` to
  `X` and rewrites a nested `(lambda …)` to `#'(lambda …)`:

  ```
  $ cat elisprs_closure_body.el     # -*- lexical-binding: t -*-
  (let ((q 5) (w 7)) (princ (format "f=%S\n" (lambda (x) (funcall (lambda () q)) 99))))
  (let ((q 5)) (princ (format "h=%S\n" (lambda (x) (mapcar (lambda (y) (+ y q)) x)))))
  $ emacs -Q --batch -l elisprs_closure_body.el
  f=#[(x) (q 99) ((q . 5))]
  h=#[(x) ((mapcar #'(lambda (y) (+ y q)) x)) ((q . 5))]
  $ elisp elisprs_closure_body.el
  f=#[(x) ((funcall (lambda nil q)) 99) ((w . 7) (q . 5))]
  h=#[(x) ((mapcar (lambda (y) (+ y q)) x)) ((q . 5))]
  ```

  So closing this means (a) macroexpanding the lambda at closure-creation time
  and storing that as `ClosureSrc::body`, then (b) porting `cconv-fv` —
  `cconv-analyze-form`'s full special-form dispatch, not a symbol scan, since
  the analysis has to respect `quote`, `let`/`let*` shadowing, a nested lambda's
  own parameters, and `setq` as a use. Approximating (b) without (a) is not an
  option that can be shipped: the pruned environment is the *runtime* one, so an
  analysis that misses a reference turns a working closure into
  `void-variable`. Deliberately left unfixed rather than approximated.

  What round 13 *did* fix is the neighbouring half of the same printout: the
  arity error now names the closure rather than the symbol (see the entry
  above), so `(f1 1 2)` differs from Emacs only in the environment field.
- ~~**`format`'s `%Ns` width and `%.Ns` precision count characters, not display
  columns.**~~ — ✅ FIXED (R14-D).

  ```
  $ emacs -Q --batch --eval '(prin1 (list (format "%.3s" "\tXY") (format "%.3s" "中XY") (format "%.3s" "中中") (format "%5s" "a\tb")))'
  ("" "中X" "中" "a\tb")
  $ elisp -e '(prin1 (list (format "%.3s" "\tXY") (format "%.3s" "中XY") (format "%.3s" "中中") (format "%5s" "a\tb")))'
  ("" "中X" "中" "a\tb")
  ```

  The width model was already in the tree — the prelude's `char-width` — just
  not reachable from `format`, which is Rust. It moved to
  `builtins::char_display_width` and `char-width` became a subr, which is what
  Emacs has anyway (`Fchar_width`, `indent.c`; `(subrp (symbol-function
  'char-width))` is `t` on 30.2). One table, one answer. Measurements the model
  reproduces: `(list (char-width ?\t) (char-width ?\n) (char-width 7)
  (char-width 127) (char-width 200) (char-width ?中) (string-width "a\t"))` =>
  `(8 0 2 2 1 2 9)` — a TAB is a flat `tab-width` rather than a distance to the
  next tab stop, which the `"a\t"` => 9 row settles.

  Both the field width and the precision are columns, for *every* conversion,
  not only `%s`: `(format "%4c|" ?中)` is `"  中|"` and `(format "%6S|" "中")` is
  `"  \"中\"|"`. `%S` also gained the precision it never applied at all —
  `(format "%.3S" "中中中")` is `"\"中"`, one column for the opening quote plus
  two for 中.

  Not covered: a raw byte inside a *multibyte* string, the `\200` display form
  the original report mentioned. `(string-width (unibyte-string 200))` is `1` on
  30.2 (U+00C8 is one column) and matches; the 4-column form belongs to
  `print-escape-nonascii`-style rendering, which is a separate model.
- **`emacs -Q --batch` starts with three buffers, elisprs with one** — ✅ FIXED
  in round 16 (R16-D).
- **A closure's body is stored unexpanded** — the second half of the closure
  entry above, recorded separately because it is observable on its own:
  `(let ((q 5)) (lambda (x) (funcall (lambda () q))))` prints
  `#[(x) (q) ((q . 5))]` in Emacs and
  `#[(x) ((funcall (lambda nil q))) ((q . 5))]` here, and a nested lambda prints
  as `#'(lambda …)` there and `(lambda …)` here. Both follow from
  `cconv-make-interpreted-closure` storing `macroexpand-all`'s output.
- Unchanged from rounds 9, 10, 11 and 12, for the reasons already recorded there:
  reader-level backquote preservation, `setf`'s gv expansion shape,
  `hash-table-size`, `aset` on a string, the warm-cache `make-symbol` re-intern,
  an empty-name uninterned symbol printing over-escaped, a void function's
  arguments still being evaluated, special forms and macros not checking arity,
  and the silent AOT run whose constants are not reconstructible.

---

## Round 15 — an integer and a float compared through `f64`, so Emacs's exact rule was lost

`(= (expt 3 34) (float (expt 3 34)))` answered `t`; Emacs answers `nil`.

`(expt 3 34)` is 16677181699666569 — a *fixnum*, since `most-positive-fixnum` is
2^61-1 on a 64-bit build — and it is past 2^53, where an `f64` runs out of
mantissa. Its float image is 16677181699666568.0, one *less*. So the integer and
its own float are different numbers, and everything turns on whether the
comparison rounds the integer or not.

Emacs does not round. `arithcompare` (data.c) decides on exact values, which is
Emacs's own rule and not the one its neighbours picked: Java, Scala and Groovy
promote the integer to `double` and accept the rounded answer, while Go rejects
a mixed pair outright. Measured, `emacs --batch`, GNU Emacs 30.2:

```text
(=  L F) => nil   (<  L F) => nil   (>  L F) => t
(=  F L) => nil   (<  F L) => t     (>  F L) => nil
(max L F) => 16677181699666569      (min L F) => 16677181699666568.0
```

elisprs rounded, in three places that had to agree and did not:

- `host::apply_num_op` — the numeric hook fusevm calls,
- `builtins::cmp` — the `=` `<` `>` `<=` `>=` subrs,
- `builtins::min_max` — `max` / `min`.

Each had an `(Int, Int)` arm comparing exactly (Round 10's fix) and a fallback
arm that ran both operands through `to_f64`. The mixed pair took the fallback.
`min` was the visible one: `(min L F)` answered the *integer* where Emacs
answers the float, because F is the smaller number even though both round to the
same `f64`.

All three now go through `host::num_cmp`, which compares exact values. A float is
a dyadic rational, so truncating it loses nothing and its fractional part breaks
a tie on equal integer parts; a NaN is incomparable and an infinity is beyond
every integer. Arithmetic is deliberately left alone — Emacs is float-contagious
there, so `(+ L 0.0)` is 16677181699666568.0 and rounding is the right answer.

One case was not closed by this crate alone. A **two-argument** comparison is
lowered to a fusevm op (`compiler.rs`, `try_native_op`), and fusevm 0.17.0
answered a mixed `Int`/`Float` pair natively — on the rounded images — without
ever consulting the hook (`vm.rs`, `cmp_int_fast`: both operands are "native
nums"), so `(= L F)` still answered `t`, as did `(/= L F)`, which the prelude
defines as `(not (= a b))`. Everything reaching the subrs — `funcall`, `apply`,
three or more arguments, `sort`, `max`, `min` — was already correct.

**Closed by the fusevm 0.22.0 bump** (round 16 rebased onto it): fusevm now
delegates exactly that pair, and the hook above answers it. Re-measured on the
bumped tree, `L` = `(expt 3 34)` and `F` = `(float L)` — every column agrees with
`emacs -Q --batch` on GNU Emacs 30.2:

```text
(= L F)  => nil   (/= L F) => t     (< L F)  => nil   (> L F)  => t
(<= L F) => nil   (>= L F) => t
(max L F) => 16677181699666569      (min L F) => 16677181699666568.0
```

---

## Round 16 — constant symbols, `defvar` vs `defconst`, and the startup buffers

The self-consistency sweep (call every bound *function* with a literal and with
an expression of the same value; anything that differs is a bug provable without
a reference implementation) reported `set-default` as the only real divergence
once macros and special forms were excluded — macros do not evaluate their
arguments, so the sweep only means anything for `functionp` symbols. Pulling on
`set-default` turned up a whole model that was missing rather than a single
builtin: elisprs had no notion of a constant symbol.

### R16-A. `nil`, `t`, and keywords were not constants — ✅ FIXED

Emacs marks exactly three kinds of symbol constant (`make_symbol_constant`), and
every writer funnels through `set_internal`, which signals `setting-constant`
with the rejected symbol as the error data. elisprs did neither. It failed in
two different directions at once:

| form | Emacs 30.2 | elisprs (before) |
| --- | --- | --- |
| `(set nil 1)` | `(setting-constant nil)` | `(set "not a symbol")` |
| `(set t 1)` | `(setting-constant t)` | `(set "not a symbol")` |
| `(set :kw 1)` | `(setting-constant :kw)` | `1` |
| `(setq :a 1)` | `(setting-constant :a)` | `1` |
| `(set-default :kw 1)` | `(setting-constant :kw)` | `1` |
| `(setq-default nil 5)` | `(setting-constant nil)` | `(set-default "not a symbol")` |
| `(makunbound t)` | `(setting-constant t)` | `(makunbound "not a symbol")` |
| `(make-local-variable nil)` | `(setting-constant nil)` | `(make-local-variable "not a symbol")` |
| `(let ((nil 1)) nil)` | `(setting-constant nil)` | `(let "binding name must be a symbol")` |
| `(let (:kw) 1)` | `(setting-constant :kw)` | `1` |
| `(defconst :dc 1)` | `(setting-constant :dc)` | `:dc` |
| `(set (intern "t") 1)` | `(setting-constant t)` | `1` |

For `nil` and `t` the condition was invented and named the *builtin* rather than
the symbol; for keywords there was no error at all and the write went through.
The `ops::SETVAR` and `ops::FSET` dispatch arms compounded it by discarding the
host's result with `let _ =`, so even a failing write let the form answer its own
value; both now `abort` on `Err` the way `GETVAR` already did.

`setting-constant` was added to the conditions whose message is re-read as error
*data* (`make_error_object`), which is what turns `"setting-constant: nil"` into
`(setting-constant nil)` rather than a message string.

The prelude was already relying on this: `macroexp--const-symbol-p` with
`any-value` detects a constant by doing `(set symbol (symbol-value symbol))`
inside a `condition-case` for `setting-constant`. That branch could never fire
before, so the predicate silently answered nil for every constant.

### R16-B. A keyword was not its own value — ✅ FIXED

The other half of the same model, and a `intern_driver` (lread.c) port. Interning
a `:`-prefixed name in the standard obarray seeds the symbol's value cell with
the symbol itself, declares it special, and makes it constant. `intern`
(`src/host.rs`) set `value: None` unconditionally, so:

```elisp
(boundp :fresh)          ; Emacs t   — elisprs nil
(default-boundp :fresh)  ; Emacs t   — elisprs nil
(default-value :fresh)   ; Emacs :fresh — elisprs (void-variable :fresh)
(special-variable-p :kw) ; Emacs t   — elisprs nil
```

`(symbol-value :a)` did answer `:a`, but only because the builtin special-cased
the name; the docstring next to it claimed `intern` seeded the cell and made it
constant, which was not true of either half. The cell is really seeded now and
the docstring describes what the code does.

**The obarray is part of the keyword test, not just the spelling.** Emacs applies
the treatment only for `initial_obarray`, so a `:`-spelled symbol created any
other way is an ordinary, writable, unbound symbol:

```elisp
(let ((s (make-symbol ":u")))
  (list (keywordp s) (boundp s) (progn (set s 1) (symbol-value s))))
;; Emacs 30.2 => (nil nil 1);  elisprs => (t nil :u)

(let* ((ob (obarray-make)) (s (intern ":ob" ob)))
  (list (keywordp s) (boundp s) (progn (set s 7) (symbol-value s))))
;; Emacs 30.2 => (nil nil 7);  elisprs => (t nil :ob)
```

`keywordp` was a name-prefix check in the prelude and answered `t` for both. It
is a subr now — only the host can tell which object the obarray holds — and the
prelude definition is gone rather than duplicated, so the
`subr_names_are_registered_once` guard still sees one registration.

`:` itself is a keyword and is constant; there is no exception for the
one-character name.

### R16-B2. The rejection happens at bind time, not at compile time

Worth recording separately because the first fix put it in the wrong place.
Emacs evaluates every initializer before it attempts the first write:

```elisp
(let ((x 0)) (list (condition-case e (let ((a (setq x 1)) (nil 2)) nil) (error e)) x))
;; Emacs 30.2 => ((setting-constant nil) 1)   — x is 1, so the init ran
```

Rejecting in `parse_binding` at compile time produced the right error object but
skipped the initializer, and — the part that actually broke — put the failure
outside the enclosing `condition-case`, because nothing ever started running. The
check lives in the `SPECBIND` / `LETBIND` dispatch arms instead. `LETBIND` opens
no scope on the failing path, so nothing needs unwinding.

### R16-C. `defvar` overwrote an existing value — ✅ FIXED

Independent of the above, found while checking that `(defvar :dv 1)` stayed
legal. `defvar` and `defconst` differ in exactly one way, and it is not the
declaration: both mark the variable special, but `defvar`'s initializer runs
*only when the variable is still void*, while `defconst` always assigns.
elisprs compiled both to an unconditional `SETVAR`.

```elisp
(progn (setq zz 5) (defvar zz 9) zz)      ; Emacs 5  — elisprs 9
(progn (defvar yy 1) (defvar yy 2) yy)    ; Emacs 1  — elisprs 2
(progn (setq zz 5) (defconst zz 9) zz)    ; Emacs 9  — elisprs 9 (control)
```

This is the rule that makes it safe to `setq` a library's variable before loading
the library, so the old behaviour silently discarded user configuration. A new
`ops::DEFVAR_INIT` writes only a void cell; `defconst` keeps `SETVAR`. It also
makes `(defvar :dv 1)` a no-op returning `:dv` — matching Emacs — because a
keyword is never void, rather than a `setting-constant` error.

### R16-D. The startup buffer list — ✅ FIXED

Carried over from round 14. `emacs -Q --batch` starts with three buffers and
elisprs started with one:

```elisp
(mapcar #'buffer-name (buffer-list))
;; Emacs 30.2 => ("*scratch*" " *Minibuf-0*" "*Messages*")
;; elisprs     => ("*scratch*")
```

`(get-buffer "*Messages*")` answered nil, so nothing could address it. Both
buffers are created in the bootstrap next to `*scratch*`, inside the built-in
arena prefix so they are never serialized as user heap. The leading space on
` *Minibuf-0*` is what marks a buffer hidden.

### R16-E. An empty closure body printed as `()` rather than `(nil)` — ✅ FIXED

Fell out of the `fset` comparisons. Emacs normalizes an absent body to the single
form `nil`, uniformly across `lambda`, `defun`, and `defmacro`:

```elisp
(prin1-to-string (lambda ()))                     ; Emacs "#[nil (nil) (t)]"  — elisprs "#[nil () (t)]"
(prin1-to-string (lambda (x)))                    ; Emacs "#[(x) (nil) (t)]"  — elisprs "#[(x) () (t)]"
(progn (defmacro m7 ()) (prin1-to-string (symbol-function 'm7)))
                                                  ; Emacs "(macro . #[nil (nil) (t)])"
```

Only the printed source is affected — an empty compiled body already evaluated
to nil in both.

### Declined this round, with the evidence

- **Closure environment pruning, and the unexpanded closure body.** Unchanged
  from round 14, and still the right refusal. Closing it needs
  macroexpand-at-closure-creation *and* a port of `cconv-fv`'s special-form
  dispatch, together: `cconv-make-interpreted-closure` macroexpands the lambda
  first and stores the expanded body, and the pruned environment *is* the runtime
  environment, so a reference the free-variable walk misses turns a working
  closure into `void-variable`. Half of it is worse than none of it.
- **Loading a file does not create Emacs's ` *load*` buffer.** Turned up while
  re-checking R16-D. `emacs -Q --batch --eval` reports the clean three, but
  `emacs -Q --batch -l FILE` reports
  `("*scratch*" " *Minibuf-0*" "*Messages*" " *load*")` — `load` reads the file
  through a buffer of its own — and elisprs reports the three either way. Same
  family as the `ert` entry below: buffers created by machinery rather than by
  the program.
- **`elisp FILE` models `emacs -l FILE`, not `emacs --script FILE`.** Same
  family, and it is observable through `char-syntax`. The two Emacs entry points
  evaluate the file in different buffers, so they read different syntax tables:

  ```text
  $ emacs -Q --batch -l probe.el     => buf " *scratch*" lisp-interaction-mode
                                        (char-syntax ?.) => 95  (?_)
  $ emacs --script probe.el          => buf " *load*"    fundamental-mode
                                        (char-syntax ?.) => 46  (?.)
  ```

  elisprs answers 95, i.e. the `-l` column, which is the invocation
  `scripts/fuzz_parity.sh` compares against. A script that reads the buffer's
  syntax table and is run under `emacs --script` will therefore disagree;
  wrapping the read in `(with-syntax-table (standard-syntax-table) …)` makes both
  agree. Closing it needs the entry point to select the initial buffer's table,
  which in turn needs the buffer machinery the ` *load*` entry above describes.
- **`other-buffer`.** Suggested as the observable for R16-D, but it is not
  implemented at all here — `src/host.rs` only mentions it in a comment — and its
  result is not a function of `buffer-list`. Measured on 30.2, with
  `(buffer-list)` = `("*scratch*" " *Minibuf-0*" "*Messages*" " *load*" "aaa")`
  and `(frame-parameter nil 'buffer-list)` = `("*scratch*")`:

  | BUFFER arg | current | `other-buffer` |
  | --- | --- | --- |
  | nil | `*scratch*` | `*Messages*` |
  | nil | `aaa` | `*Messages*` |
  | `*scratch*` | `aaa` | `*Messages*` |
  | `*Messages*` | `*scratch*` | `*scratch*` |
  | nil (after killing `*Messages*`) | `aaa` | `aaa` |

  No first-match or last-match rule over `buffer-list` reproduces all five rows.
  What does: buffers in the frame's own buffer list are demoted to the fallback
  (`notsogood`) and only used when nothing else qualifies, which is why
  `*scratch*` — the sole entry of `(frame-parameter nil 'buffer-list)` — is never
  returned unless it is the only candidate left. That is the `record_buffer` MRU
  model, and elisprs has no frame representation at all (zero references to
  `selected-frame` or `frame-parameter`). A version that returns a plausible but
  wrong successor is worse than the current `void-function`.
- **`(fset t …)` and `defvaralias` onto `nil`/`t`.** One shared root cause:
  `nil` and `t` are `Value::Undef` / `Value::Bool(true)` here, not arena symbols,
  and `alias_of` is an `Option<u32>` into the arena. Emacs allows both —
  `(progn (fset t (lambda () 42)) (funcall t))` is `42`, and
  `(progn (defvaralias 'xa nil) (setq xa 5))` signals `(setting-constant xa)`,
  naming the *alias*. Supporting the write without the read-back would be a
  silent wrong value, so both are left alone. The alias side that does not need
  arena identity — a constant as the *alias* — is fixed:
  `(defvaralias nil 'x)` now signals
  `(error "Cannot make a constant an alias: nil")`, which is a plain `error` in
  Emacs, not `setting-constant`.

### Not a bug — sweep artifacts

Recorded so the next round does not re-investigate them. The sweep flags any pair
that differs, and these differ for reasons that are not divergences:
`time-convert` / `time-to-seconds` (clock), `make-temp-name` / `sxhash-eq` /
`sxhash-eql` (identity or randomness), `unintern` / `kill-buffer` /
`re-search-forward` / `search-backward` / `skip-chars-forward` (stateful — the
first call of the pair changes what the second sees), and the
`Error setting nil: …` line on stderr, which is `custom-theme-set-variables`'
own `condition-case` handler reporting a call the sweep made with nil.

### Found this round, not fixed — two failures that predate it

Both reproduce byte-identically at the round's start commit
(`2156c2e1cab92914078932e17965d3dd82b7b5cf`), so neither is a regression from the
work above. Neither the tests nor the examples were touched to hide them.

- **`ert` runs a test body in `*scratch*`; Emacs runs it in a temp buffer.**
  The mechanism is right and is still open (see round 18 for the `ert.el`
  citation), but the conclusion drawn here was wrong on both halves, and
  re-measured in round 18: `emacs -Q --batch -l examples/char-syntax-tables.el`
  **FAILS** `st-standard-table` — the pinned 95 is the answer for a TOP-LEVEL
  form under `-l`, not for an ERT body, which Emacs runs in ` *temp*` where
  `(char-syntax ?.)` is 46. So the expectation is wrong too, and the example
  passed here only because elisprs's ERT does not switch buffers. The
  whole difference is which buffer is current inside the body:

  ```elisp
  (require 'ert)
  (ert-deftest where-am-i ()
    (message "buffer=%S mode=%S char-syntax(.)=%S"
             (buffer-name) major-mode (char-syntax ?.))
    (should t))
  (ert-run-tests-batch-and-exit)
  ;; Emacs 30.2 => buffer=" *temp*"   mode=fundamental-mode        char-syntax(.)=46
  ;; elisprs     => buffer="*scratch*" mode=fundamental-mode        char-syntax(.)=95
  ```

  `*scratch*` carries the lisp syntax table, where `.` is a symbol constituent
  (`_`, 95); a temp buffer carries the standard table, where it is punctuation
  (`.`, 46). Everything else agrees — `(aref (standard-syntax-table) ?.)` is
  `(1)` in both, and `(with-temp-buffer (char-syntax ?.))` is 46 in both. The fix
  is to run each `ert` body inside a temp buffer, but that changes the current
  buffer for every existing example self-test at once, so it wants its own round
  with a full `--test examples` re-run rather than a drive-by.
- **`regexp::tests::classes_pass_through`** (a `--lib` unit test) fails at the
  start commit: `[[:alpha:]]` is expected to pass through unchanged and is
  rewritten to `[\p{Alphabetic}\p{M}]`. Untouched here; it is the unit-test
  counterpart of the R9-H `[:class:]` work already recorded above.

---

## Round 17 — the entry point's own state, and the `format-message` family

Round 16 closed with two entries in "declined": the ` *load*` buffer, and
`elisp FILE` modeling `emacs -l FILE` rather than `emacs --script FILE`. Both
turned out to be the same missing piece, and it was small. This round is the
sweep that finished the audit and the fixes that fell out of it.

The observable × entry-point table, all measured on **GNU Emacs 30.2** with one
probe file run three ways (`--eval '(load FILE)'`, `-l FILE`, `--script FILE`),
against `elisp FILE` on the tree at the end of this round. `--eval` and `-l`
agreed on every row, so they share a column.

| observable | `--eval` / `-l` | `--script` | `elisp FILE` | `elisp --script FILE` |
| --- | --- | --- | --- | --- |
| `(buffer-name)` | `"*scratch*"` | `" *load*"` | `"*scratch*"` ✅ | `" *load*"` ✅ |
| `major-mode` | `lisp-interaction-mode` | `fundamental-mode` | `fundamental-mode` ❌ | `fundamental-mode` ✅ |
| `(buffer-list)` | 3 + `" *load*"` | 3 + `" *load*"` | 3 + `" *load*"` ✅ | 3 + `" *load*"` ✅ |
| `load-file-name` | the file | the file | the file ✅ | the file ✅ |
| `noninteractive` | `t` | `t` | `t` ✅ | `t` ✅ |
| `command-line-args-left` / `argv` | args after the file | args after the file | args after the file ✅ | args after the file ✅ |
| `(eq (syntax-table) (standard-syntax-table))` | `nil` | `t` | `nil` ✅ | `t` ✅ |
| `(char-syntax ?.)` | `95` | `46` | `95` ✅ | `46` ✅ |
| `(char-syntax ?\;)` | `60` | `46` | `60` ✅ | `46` ✅ |
| `(aref (syntax-table) ?.)` | `(3)` | `(1)` | `(3)` ✅ | `(1)` ✅ |
| `(string-match "\\s_" ".")` | `0` | `nil` | `0` ✅ | `nil` ✅ |
| `(skip-syntax-forward "w_")` over `"foo.bar ;c"` | `7` | `3` | `7` ✅ | `3` ✅ |
| `(forward-word 1)` | `4` | `4` | `4` ✅ | `4` ✅ |
| `(forward-sexp 1)` | `8` | `4` | void ❌ | void ❌ |
| `(scan-sexps 1 1)` | `8` | `4` | void ❌ | void ❌ |
| `(parse-partial-sexp …)` / `syntax-ppss` | `t` / `nil` | `nil` / `nil` | void ❌ | void ❌ |
| `thing-at-point` / `forward-symbol` | `"foo.bar"` / `8` | `"foo"` / `4` | no `thingatpt` ❌ | no `thingatpt` ❌ |

Everything not marked ❌ agreed. The three ❌ rows are described under "still
open" at the end of this section.

### R17-A. `elisp --script FILE` — ✅ ADDED (the R16 boundary, closed)

The two Emacs file entry points evaluate the file in different buffers, so they
read different syntax tables, and every `char-syntax` / `\sC` / `skip-syntax-*`
answer follows:

```text
$ emacs -Q --batch -l probe.el   => buf "*scratch*", lisp-interaction-mode, (char-syntax ?.) => 95
$ emacs --script    probe.el     => buf " *load*",   fundamental-mode,      (char-syntax ?.) => 46
```

R16 declined this because "closing it needs the entry point to select the initial
buffer's table, which in turn needs the buffer machinery the ` *load*` entry
describes." Building that buffer (R17-B) is what made it cheap: with ` *load*`
live, `--script` is `set-buffer` to it, and `--current-syntax-table--` is
buffer-local — unset there — so the standard table falls out with no table
plumbing at all. `elisp FILE` is unchanged and still the `-l` column, which is
what `scripts/fuzz_parity.sh` compares against.

The entry point is folded into `cache::schema_key`, because a top-level form that
reads the buffer can change how a *later* form macro-expands; chunks compiled
under one entry point must not be replayed under the other.

### R17-B. Loading a file did not create Emacs's ` *load*` buffer — ✅ FIXED

`emacs -Q --batch --eval` reports the clean three; `emacs -Q --batch -l FILE`
reports four. mule.el `load-with-code-conversion` is explicit about why:

```elisp
(let ((buffer (generate-new-buffer " *load*")) …)
  (unwind-protect (with-current-buffer buffer … (insert-file-contents fullname)) …
    (kill-buffer buffer)))
```

so the buffer exists for the duration of the load, holds the file's text, and is
killed on the way out. Measured on 30.2, a nested load nests:

```text
outer during: ("*scratch*" " *Minibuf-0*" "*Messages*" " *load*")
inner during: ("*scratch*" " *Minibuf-0*" "*Messages*" " *load*" " *load*-711551")
outer after:  ("*scratch*" " *Minibuf-0*" "*Messages*" " *load*")
```

elisprs reproduces all three lines now, including the random suffix (R17-C).

The slot is reserved in `ElispHost::new` — inside the built-in arena prefix — and
left *dead*, so `elisp -e` (the `--eval` model) still reports three. `eval_file`
revives it. Reserving rather than allocating is what keeps the bytecode cache
honest: a cache hit skips the prelude entirely, so an arena handle allocated on
the miss path would not exist on the hit path. Both paths now see the same
handle, and the source is read on both (a hit that skipped the read would make
`(buffer-size)` depend on whether the cache was warm).

**Named boundary:** point in ` *load*` is 1, where `insert-file-contents` leaves
it. Emacs's is the reader's *current* position (176 partway through a 1043-char
probe file). elisprs reads every top-level form before running any of them, so
there is no meaningful "the read is here" position while the file's own code
observes it.

### R17-C. `generate-new-buffer-name` ignored both of its special cases — ✅ FIXED

`Fgenerate_new_buffer_name` (buffer.c) is not a `<N>` counter:

```c
  if ((!NILP (ignore) && !NILP (Fstring_equal (name, ignore)))
      || NILP (Fget_buffer (name)))
    return name;
  if (SREF (name, 0) != ' ') /* See bug#1229.  */
    genbase = name;
  else
    { int i = get_random () % 1000000;
      genbase = concat2 (name, "-<i>");
      if (NILP (Fget_buffer (genbase))) return genbase; }
  for (ptrdiff_t count = 2; ; count++)
    { gentemp = concat2 (genbase, "<count>");
      if (!NILP (Fstring_equal (gentemp, ignore)) || NILP (Fget_buffer (gentemp)))
        return gentemp; }
```

Two behaviors were missing. Measured on 30.2:

```text
(generate-new-buffer-name " *hid*")           ; taken => " *hid*-368192", not " *hid*<2>"
(generate-new-buffer-name "abc" "abc")        ; => "abc",     elisprs "abc<2>"
(generate-new-buffer-name "abc" "abc<2>")     ; => "abc<2>",  elisprs "abc<3>"
```

The IGNORE argument was declared (`s("generate-new-buffer-name", 1, Some(2), …)`)
and dropped on the floor, which silently disabled `rename-buffer`'s UNIQUE
argument (R17-D) — the only in-tree caller that passes one.

### R17-D. `rename-buffer` ignored UNIQUE, and accepted the empty name — ✅ FIXED

`Frename_buffer` (buffer.c) uses IGNORE = the current buffer's own name, which is
why renaming a buffer to a name it already holds succeeds in *both* spellings.
Measured on 30.2, with a live buffer `taken`:

| form | Emacs 30.2 | elisprs before |
| --- | --- | --- |
| `(rename-buffer "taken" t)` | `"taken<2>"` | error, "is in use" |
| `(rename-buffer "taken")` | error | error ✅ |
| `(rename-buffer "s2")` twice | `"s2"` | `"s2"` ✅ |
| `(rename-buffer "s2" t)` on itself | `"s2"` | error |
| `(rename-buffer "")` | error, "Empty string is invalid as a buffer name" | `""` |

The error text also gains its curved quotes: `error()` in C runs its template
through `format-message` (R17-F), so Emacs reports
`Buffer name ‘taken’ is in use`.

### R17-E. `skip-syntax-forward` / `skip-syntax-backward` were void — ✅ ADDED

The syntax-class counterparts of `skip-chars-*`, and the base of most word and
symbol motion. Ported from `skip_syntaxes` (syntax.c): the C builds a 256-entry
fastmap over syntax *class codes*, complemented in place when SYNTAX begins with
`^`; the port carries the accepted classes as a list and flips the membership
test, which is the same thing without the array. `syntax_spec_code` is the
inverse of `--syntax-code-spec--` plus `-` as an alias for whitespace; every
other unlisted character addresses a slot no real class can match, so
`(skip-syntax-forward "Z")` skips nothing rather than signalling.

All 22 rows of the edge-case probe match `emacs -Q --batch -l` byte for byte,
including LIM clamping to `[point-min, point-max]`, a marker LIM, narrowing, the
negated form, and `(wrong-type-argument stringp 5)` for a non-string SYNTAX.

### R17-F. `error`, `user-error` and `message` used `format`, not `format-message` — ✅ FIXED

`Ferror` is literally `Fsignal (Qerror, list1 (Fformat_message (nargs, args)))`,
and `Fmessage` is `styled_format (nargs, args, true)`, so the default
`text-quoting-style` of `curve` applies to all three. Only the *template* is
translated — a substituted argument is not re-scanned. Measured on 30.2:

```elisp
(error "a `b' c")          ; "a ‘b’ c"      elisprs "a `b' c"
(error "a %s" "x `y'")     ; "a x `y'"      (argument untouched — control)
(user-error "a `b'")       ; "a ‘b’"        elisprs "a `b'"
(message "a `b' c")        ; "a ‘b’ c"      elisprs "a `b' c"
(signal 'error '("a `b'")) ; "a `b'"        (signal does not format — control)
(format "a `b' c")         ; "a `b' c"      (format never curves — control)
```

### R17-G. `substitute-command-keys` did not honor `\=` — ✅ FIXED

The mirror image of R17-F, and the reason the two cannot share an implementation:
`substitute-command-keys` treats `\=` as an escape that quotes the next character
and is discarded, and `format-message` does not. elisprs implemented both as the
same plain `string-replace` pair, so both were wrong in opposite directions.
Measured on 30.2:

| input | `substitute-command-keys` | `format-message` |
| --- | --- | --- |
| `"a \\=`b"` | `"a `b"` | `"a \\=‘b"` |
| `"a \\=\\= b"` | `"a \\= b"` | — |
| `"a \\=\\[f] b"` | `"a \\[f] b"` | — |
| `"a \\=' b"` | `"a ' b"` | — |
| `"a \\="` (nothing follows) | `"a \\="` | — |

### R17-H. `(message nil)` signalled, and batch `message` skipped the pending newline — ✅ FIXED

Two things in `Fmessage`'s batch path. First, a nil or empty template clears the
echo area and answers the argument unchanged:

```c
  if (NILP (args[0]) || (STRINGP (args[0]) && SBYTES (args[0]) == 0))
    { message1 (0); return args[0]; }
```

so `(message nil)` is nil in Emacs and was `(wrong-type-argument stringp nil)`
here — the error `(message t)` is supposed to have exclusively.

Second, `message_to_stderr` (xdisp.c) flushes `noninteractive_need_newline`,
which print.c's `printchar`/`strout` set on *every* batch write to stdout:

```c
  if (noninteractive_need_newline)
    { noninteractive_need_newline = false; errputc ('\n'); }
  if (STRINGP (m)) errwrite (SDATA (s), SBYTES (s));
  if (STRINGP (m) || !cursor_in_echo_area) errputc ('\n');
```

That is what keeps a `princ` on stdout and a following `message` on stderr off
the same line, and — since `cursor_in_echo_area` is always false in batch — it is
why `(message nil)` emits *two* newlines. A probe mixing `princ` and `message`
now produces byte-identical stderr under `emacs -Q --batch -l` and `elisp`
(`\n a ‘b’ c \n \n a `b' \n \n \n`); before, elisprs emitted neither the leading
flush nor the blanks. `with-output-to-string` captures instead of writing to
stdout, so it correctly does not set the flag.

### R17-I. `command-line-args`, `command-line-args-left` and `argv` were void — ✅ ADDED

`emacs -l FILE a b c` gives `argv` = `command-line-args-left` = `("a" "b" "c")`
(startup.el makes `argv` a `defvaralias` of the other, so `(setq argv …)` is
visible through both names) and `command-line-args` = the whole invocation.
All three were unbound here, so a script could not see its own arguments at all.

They are (re)set by the entry point on both cache paths, never baked into the
heap image: the clean prelude snapshot is captured *before* they are installed,
so a cache hit cannot replay the previous run's arguments. Verified across three
consecutive runs of the same cached script with different arguments.

### Still open, with the evidence

- **`major-mode` is `fundamental-mode` under `elisp FILE`; Emacs's `-l` column is
  `lisp-interaction-mode`.** Only the initial buffer's syntax *table* is modeled
  (`src/prelude.rs`, `(set-syntax-table emacs-lisp-mode-syntax-table)`); the mode
  chain `prog-mode → lisp-data-mode → emacs-lisp-mode → lisp-interaction-mode` is
  not ported, and `define-derived-mode` bodies pull in font-lock, keymaps and
  hook variables that nothing else here needs. Every syntax-derived observable
  already agrees, so the symbol itself is the whole divergence. Note that
  `elisp --script FILE` is correct — `--script` really is `fundamental-mode`.
- **`forward-sexp` / `backward-sexp` / `scan-sexps` / `scan-lists` / `up-list` /
  `down-list` / `forward-list`, and `parse-partial-sexp` / `syntax-ppss`.** All
  void. These are one port, not seven: `Fforward_sexp` is `scan_lists`, and
  `scan_lists` and `Fparse_partial_sexp` share `syntax.c`'s comment/string state
  machine (`scan_sexps_forward`, `forw_comment`, `back_comment`) including the
  two-character comment delimiters, nested comments, `syntax-propertize`
  properties and the `parse-sexp-ignore-comments` flag. `skip-syntax-*` (R17-E)
  needs none of that, which is why it is done and these are not. Doing a subset —
  `forward-sexp` over balanced parens with no comment handling — would answer
  plausibly on the common case and wrongly inside a string or comment, which is
  worse than void.
- **`thingatpt` is not available**, so `thing-at-point`, `bounds-of-thing-at-point`
  and `forward-symbol` are unreachable. `forward-symbol` is
  `(skip-syntax-forward "w_")` and would work today; the rest of the library is
  built on `forward-sexp` and the `*-at-point` provider table, so it waits on the
  entry above.
- **`buffer-modified-p`** is void, so one row of the ` *load*` probe cannot be
  compared at all. Not attempted here; it is buffer bookkeeping rather than
  entry-point state. (This entry also named `buffer-file-name`; re-measured in
  round 18, that one is bound and answers `nil`, as Emacs's does in batch.)

---

## Round 18 — the scanner, and what the harnesses structurally cannot see

Round 17 closed the entry-point boundary and left three rows of its table void:
`forward-sexp`, `scan-sexps` and `parse-partial-sexp`/`syntax-ppss`. Those are
this round's opening. The rest of the round audits the two things that sit above
the oracle: what each harness is *incapable* of reporting, and which recorded
claims were never true.

Oracle: **GNU Emacs 30.2** at `/opt/homebrew/bin/emacs` (`emacs --version` =>
`GNU Emacs 30.2`). Entry points measured: `emacs -Q --batch --eval` (modelled by
`elisp -e`), `emacs -Q --batch -l FILE` (modelled by `elisp FILE`), and
`emacs --script FILE` (modelled by `elisp --script FILE`).

### R18-A. Harness blind-spot census

What each harness is *structurally* unable to report — not "has not caught yet",
but "cannot, by construction".

| harness | cannot see | why |
| --- | --- | --- |
| `tests/examples.rs` | a script that ran **no tests** | `ert-run-tests-batch-and-exit` exits 0 after `Ran 0 tests`. A renamed `ert-deftest`, or one moved inside a false `when`, drops coverage to zero and still passes. **CLOSED** (R18-B) |
| `tests/examples.rs` | a script whose tests were all **skipped** | same: `Ran 5 tests: 0 unexpected, 5 skipped.` exits 0. **CLOSED** (R18-B) |
| `tests/examples.rs` | wrong *output* | only the exit status is checked. The examples are self-checking, so a wrong value fails from the inside — but a wrong value its own `should` agrees with is invisible. Not closed: the only honest fix is an Emacs-side oracle, and the examples depend on the preloaded prelude, so Emacs cannot run them |
| `tests/examples.rs` | entry-point and cache-path divergence | every example runs as `elisp FILE`, never `--script`, never twice. A `--script`-only or warm-cache-only regression cannot appear |
| `scripts/fuzz/gen.el` | anything with **buffer or text state** | every generated form must be pure and bounded, so `insert`/`point`/`goto-char`/narrowing/markers/buffer text properties are never emitted. The entire text-editing subsystem — including this round's scanner — is unreachable |
| `scripts/fuzz/gen.el` | anything with **syntax tables** | no `modify-syntax-entry`, `with-syntax-table`, `char-syntax` in the call table |
| `scripts/fuzz/gen.el` | **multi-form** behavior | one form per line, evaluated independently: `setq` across forms, `defvar` semantics, dynamic binding, `defun`/`defmacro` definition order, and load-order effects are all out of reach |
| `scripts/fuzz/gen.el` | **non-local exit** shapes | no `catch`/`throw`/`unwind-protect`/`condition-case` in the call table |
| `scripts/fuzz/gen.el` | astral-plane and raw-byte characters | the char pool is `?a ?z ?A ?0 ?\s ?\n ?\t ?é` |
| `scripts/fuzz/drive.el` | **stdout, stderr, exit code, the message buffer, point** | the comparison is `prin1` of the value, or of the error object. A form that prints the wrong thing and returns the right thing is parity |
| `scripts/fuzz/drive.el` | a divergence past character **400** | results are clipped. Two results agreeing for 400 characters compared *equal*. **NARROWED** (R18-C) |
| `scripts/fuzz/drive.el` | dynamic-binding paths | `(eval FORM t)` — lexical only |
| `scripts/fuzz/drive.el` | a library Emacs does not preload but elisprs does | it `require`s `cl-lib`/`seq`/`subr-x` on the Emacs side to compare like with like, which also hides any case where elisprs providing something early is itself the divergence |
| `scripts/fuzz_parity.sh` | a **corpus generator** mismatch | the generator runs under `$EMACS`, the same binary the version gate pins. Verified separately that it does not matter: generating 400 forms at seed 1 under `emacs` and under `elisp` gives byte-identical corpora (`diff` empty), so `gen.el`'s claim to be engine-independent is TRUE |
| the in-process `eval_str` suites | anything about the **cache** | they call `reset_host()` + `eval_str`; `~/.elisprs/scripts.rkyv` is never consulted |
| the in-process `eval_str` suites | **entry-point** variation | always the `--eval` model (`*scratch*`, `lisp-interaction-mode`), so a syntax-table-derived expectation captured under `-l`/`--script` cannot be checked here |
| the in-process `eval_str` suites | a **fabricated** expectation | every expectation is a frozen string literal with no live oracle. Nothing in the harness can tell "Emacs said this once" from "someone typed this" |
| all of the above | a **stack-depth** regression | the shipped binary runs the interpreter on a 512 MiB thread (`INTERP_STACK_BYTES`); a test thread gets 2 MiB. This round hit it: `cl-flet` around the scanner's largest form pushed prelude loading past 2 MiB and aborted seven suites with `stack overflow` while `./target/debug/elisp` ran the same code fine. The closure was rewritten as a plain lexical `lambda`; the asymmetry itself remains |

### R18-B. `tests/examples.rs` accepted a script that tested nothing — ✅ CLOSED

The harness now parses ERT's summary line and requires the count to equal the
number of top-level `(ert-deftest ` forms in the file, with zero unexpected
results and not every test skipped. Measured over all 71 examples before the
change: 71/71 already satisfy it (`Ran N` equals the `ert-deftest` count in every
file; one file, `examples/ert.el`, skips exactly one of five on purpose, which is
why the rule is "not *all* skipped" rather than "none skipped"). It costs no
extra runtime — the output was already captured for the failure message.

### R18-C. `scripts/fuzz/drive.el` clipped away divergences — ✅ NARROWED

`fz-clip` truncated a result at 400 characters and appended a constant marker, so
two results that agree for 400 characters and then differ printed the same line
under both engines and were counted as parity. The marker now carries the full
length and the last 40 characters, both computed from the string itself, so they
introduce no oracle of their own. Still not a proof: a divergence confined to the
middle of a >400-character result with the same total length and the same tail is
still invisible.

### R18-D. The `syntax.c` scanner family — ✅ ADDED

Ported as one machine, from `syntax.c` (Emacs 30.2): `scan_lists`,
`scan_sexps_forward`, `forw_comment`, `back_comment`, `char_quoted`,
`prev_char_comend_first`, `find_defun_start`, `in_2char_comment_start`,
`internalize_parse_state`, plus `Fscan_lists`, `Fscan_sexps`,
`Fparse_partial_sexp`, `Fforward_comment`, `Fbackward_prefix_chars`,
`Fmatching_paren`, and `lisp.el`'s motion commands and `syntax.el`'s
`syntax-ppss`. Round 17 declined a subset on the grounds that
"`forward-sexp` over balanced parens with no comment handling would answer
plausibly on the common case and wrongly inside a string or comment"; that still
holds, which is why the comment/string state machine is in.

`scan_sexps_forward` is one C function with eleven labels and a fallthrough
switch. It is transcribed as an explicit label machine — a `label` variable
holding the C's program counter — rather than re-derived as structured elisp,
because re-deriving the control flow is the step that turns a port into a
rewrite.

Verification: 236 differential probes under `emacs -Q --batch -l` and under
`elisp`, covering balanced text, strings, escapes, C-style `/* */` and `//`
comments in both `parse-sexp-ignore-comments` settings, nested `#| |#`, generic
string and comment fences, the `$` math class, resumption from a partial state
(including one stopped between the two halves of a two-character delimiter),
`targetdepth`, `stopbefore`, `commentstop`, the `syntax-table` text property,
every motion command, and the error shapes. **236/236 agree**, on the cold and
the warm cache path alike.

The three ❌ rows of round 17's entry-point table are now:

| observable | `--eval` / `-l` | `--script` | `elisp FILE` | `elisp --script FILE` |
| --- | --- | --- | --- | --- |
| `(forward-sexp 1)` | `8` | `4` | `8` ✅ | `4` ✅ |
| `(scan-sexps 1 1)` | `8` | `4` | `8` ✅ | `4` ✅ |
| `(nth 4 (parse-partial-sexp …))` / `(nth 4 (syntax-ppss …))` | `t` / `t` | `nil` / `nil` | `t` / `t` ✅ | `nil` / `nil` ✅ |

(The `parse-partial-sexp` row is re-measured here with a probe of its own —
`"foo.bar ;c"` inserted into the entry point's buffer, asking whether position
`point-max` is inside a comment — so its `--eval`/`-l` cell is `t`, not the
`t` / `nil` pair round 17 recorded for its differently-shaped probe.)

**Named boundary:** `syntax-ppss` parses from `point-min` on every call instead
of memoizing in `syntax-ppss-cache` / `syntax-ppss-last`. That is exactly what
Emacs does on a cold cache, which is the only state a batch process is ever in;
the difference is speed, plus elements 2 and 6, which Emacs's own docstring
already says "cannot be relied upon".

**Named boundary:** `syntax-propertize` runs `syntax-propertize-function` (nil by
default, so a no-op) but does not implement `syntax-propertize-rules` or the
`syntax-multiline` machinery.

### R18-E. Locale

`grep -rn 'setlocale' src/` finds nothing: elisprs never calls `setlocale(3)`, so
its libc stays in the C locale and **no elisprs answer probed here changes with
`LC_ALL`**. All 43 frozen case/time expressions in the tests produce byte-identical
output under `LC_ALL=en_US.UTF-8`, `LC_ALL=C` and `LC_ALL=de_DE.UTF-8`, and the
case tests pass under all three. The exposure is on the *oracle* side.

Three frozen records encode an Emacs answer that only holds under an English
`LC_TIME`, so re-deriving them on a German or French machine would produce a
different string:

| record | frozen | `LC_ALL=de_DE.UTF-8` Emacs | `LC_ALL=fr_FR.UTF-8` Emacs |
| --- | --- | --- | --- |
| `tests/eval.rs:1833` `(format-time-string "%A %B %e, %Y" 0 t)` | `"Thursday January  1, 1970"` | `"Donnerstag Januar  1, 1970"` | `"jeudi janvier  1, 1970"` |
| `tests/eval.rs:1841` `(format-time-string "%I:%M %p" 0 t)` | `"12:00 AM"` | `"12:00 "` | `"12:00 "` |
| `tests/eval.rs:1845` `(format-time-string "%j (%a)" 0 t)` | `"001 (Thu)"` | `"001 (Do.)"` | `"001 (jeu.)"` |

`LC_ALL=C` is safe for all three — C and `en_US.UTF-8` give byte-identical Emacs
output for `%A %B %a %b %p %c`. Left as they are, and named here rather than
"fixed", because the frozen values are what elisprs structurally produces: it
hardcodes the English tables and has no `system-time-locale`.

Still open from the sweep, each verified against 30.2 and none of them
locale-*dependent* in elisprs:

- `%x` and `%X` are unimplemented — `(format-time-string "%x" 0 t)` answers
  `"%x"` where Emacs answers `"01/01/1970"` (and `"01/01/70"` under `LC_ALL=C`,
  the only C-vs-en_US drift found anywhere). `%Ec %EX %Ex` and `%Om %Od`
  likewise.
- `system-time-locale`, `system-messages-locale` and `locale-coding-system` are
  void; Emacs binds all three (the first two nil, the third `utf-8-unix` — and
  `nil` under `LC_ALL=C`).
- `locale-info` is void.
- `(current-time-zone 0)` answers `(-18000 nil)` where Emacs names the zone,
  `(-18000 "EST")`. `(current-time-zone 0 t)` agrees: `(0 "UTC")`.
- `(string-collate-equalp "a" "A" nil t)` is t here, nil on this Emacs — but this
  macOS build has no working collation at all (its own docstring says so, and it
  ignores an explicit LOCALE argument), so that row is darwin-scoped. On a glibc
  box the divergence would invert and `string-collate-lessp` on non-ASCII would
  become locale-sensitive in Emacs while staying `string-lessp` here. **Not
  verified from this machine.**

### R18-F. `capitalize` / `upcase-initials` — ✅ FIXED

See the CHANGELOG entry. Measured character by character over the whole BMP
(55,295 code points, `(capitalize (string C))` and `(upcase-initials (string C))`
under both engines): **0 remaining behavioral differences.**

### R18-G. Emacs 30.2's case tables lag Unicode — NOT FIXED, measured

Sweeping `(upcase C)` and `(downcase C)` over every code point:

| range | code points | where elisprs maps a character Emacs 30.2 leaves alone |
| --- | --- | --- |
| BMP (1–0xD7FF) | 55,295 | 19 |
| SMP (0x10000–0x1FFFF) | 65,536 | 94 |

and the same sweep for `capitalize`/`upcase-initials` leaves 8 in the BMP, all a
subset of the 19. Examples: U+0131 ı, U+017F ſ, U+019B ƛ, U+0264 ɤ, U+212A KELVIN
SIGN, the U+A7Bx Latin Extended-D additions, and in the SMP the Vithkuqi, Garay
and Old Hungarian blocks. There is no logic to fix: Rust's Unicode tables are
newer than the `uni-*.el` tables this Emacs was built with, and some entries
(ı → I) Emacs deliberately omits because its case table is a *pairing* and i → I
already owns the target. Freezing an exclusion list would pin this tree to one
Emacs build's Unicode version, so it is recorded rather than encoded.

Reproduce:

```sh
emacs -Q --batch --eval '(dotimes (c 55296) (princ (format "%d %d %d\n" c (upcase c) (downcase c))))' > /tmp/a
# `elisp -e' prints the expression's own value too, so drop the trailing `nil'.
elisp -e '(dotimes (c 55296) (princ (format "%d %d %d\n" c (upcase c) (downcase c))))' \
  | grep -v '^nil$' > /tmp/b
diff /tmp/a /tmp/b | grep -c '^<'
```

### R18-H. The initial buffer's syntax table did not survive a cache hit — ✅ FIXED

The worst thing found this round, and exactly the failure mode the cache rules
exist for. The prelude ends with `(set-syntax-table emacs-lisp-mode-syntax-table)`,
modelling `emacs -Q --batch` starting in `*scratch*` under `lisp-interaction-mode`.
That is a **buffer-local** binding, and buffer locals live in the buffer struct,
not in the arena — so the heap image does not carry it, and a cache hit, which
skips the prelude entirely, left the initial buffer on `standard-syntax-table`:

```text
$ elisp probe.el   # run 1, cold
top buffer="*scratch*" table-is-standard=nil char-syntax(.)=95
$ elisp probe.el   # run 2, warm
top buffer="*scratch*" table-is-standard=t   char-syntax(.)=46
$ emacs -Q --batch -l probe.el
top buffer="*scratch*" table-is-standard=nil char-syntax(.)=95
```

Every syntax-derived observable followed: `char-syntax`, `\sC` regexps,
`skip-syntax-*`, `forward-word`, and this round's whole scanner family answered
the `--script` column on a warm cache and the `-l` column on a cold one. It also
defeated the twice-per-example guard in `scripts/run_examples.sh`, and it is why
`examples/char-syntax-tables.el` was observed both passing and failing.

Fixed in `install_entry_point_state`, the one place both cache paths run through
— the same treatment `command-line-args` got in R17-I, and for the same reason:
per-run state must never be reconstructed from the image. Verified over three
consecutive runs of the same cached file on both entry points.

### R18-I. `when` / `unless` with an EMPTY body expanded wrongly — ✅ FIXED

subr.el's `when` has two arms, and only the first was ported:

```elisp
(defmacro when (cond &rest body)
  (if body (list 'if cond (cons 'progn body))
    (macroexp-warn-and-return … (list 'progn cond nil) '(empty-body when) t)))
```

so `(macroexpand '(when x))` is `(progn x nil)` in Emacs 30.2 and was
`(if x (progn))` here; `(macroexpand '(unless x))` is `(progn x nil)` and was
`(if x nil)`. The value is the same either way, so nothing but `macroexpand`
could see it — which is precisely why it survived. (The warning itself is not
emitted: `macroexp-warn-and-return` needs the byte-compiler's diagnostic
channel, which this tree does not model.)

### R18-K. Differential fuzz, after the round's changes

`scripts/fuzz_parity.sh -n 1200 -s 18` and `-n 1500 -s 181`, against the pinned
GNU Emacs 30.2 oracle. The second seed found one regression from this round's
`capitalize` work and nothing else:

```text
#1431  (string-width (capitalize -1))
  emacs: !(wrong-type-argument char-or-string-p -1)
  elisp: !(wrong-type-argument characterp -1)
```

Routing a *character* argument through the title-case table first reported
`characterp` where `upcase` reports `char-or-string-p`, and would also have
rejected the above-range integers Emacs returns unchanged (it reads their high
bits as event modifiers). Fixed, with a regression test. Both seeds then report
**1200/1200** and **1500/1500** forms agreeing with Emacs.

### R18-J. Doc-claim audit

Every behavioral claim in README.md, CHANGELOG.md and BUGS.md was extracted and
run under both engines: **266 probes**, ~340 individual assertions.

| verdict | count |
| --- | --- |
| TRUE | 255 |
| FALSE — the code is wrong | 4 |
| FALSE — the doc is stale or was never true | 7 |

Separately, all **3,338** `assert_eq!` pairs in `tests/*.rs` were extracted and
re-run against the live oracle. 3,278 matched exactly; 55 of the 60 mismatches
are harness artifacts (a function Emacs 30.2 does not have, a cwd-relative
filesystem test, a stdout side effect, or a file whose own header says its
expectations were captured from the running interpreter rather than from Emacs).

**Five were fabricated** — in files that state "Every expectation was taken from
GNU Emacs 30.2", pinning a string no version of Emacs produces. A stale pin at
least described some real version; a fabricated one never did, and a version
gate on the oracle cannot catch it, because gating the oracle does not check
that the expectation ever came from the oracle.

| pin | claimed as Emacs 30.2 | Emacs 30.2 actually says | disposition |
| --- | --- | --- | --- |
| `tests/parity_macroexpand_intrinsics.rs:23` `(macroexpand '(when x))` | `(if x (progn))` | `(progn x nil)` | code fixed (R18-I), pin corrected |
| `tests/parity_macroexpand_intrinsics.rs:31` `(macroexpand '(unless x))` | `(if x nil)` | `(progn x nil)` | code fixed (R18-I), pin corrected |
| `tests/parity_record_type.rs:76` `(mapcar #'identity (record 'foo 1 2))` | `(wrong-type-argument sequencep #s(foo 1 2))` | `(nil t t)` — no signal | pin kept, relabelled as a deliberate divergence with its own test |
| `tests/parity_bool_vector.rs:170` `(read "#&10\"\377\3\"")` | `(10 t t t t)` | `(invalid-read-syntax "#&...")` | pin kept, relabelled; elisprs has no unibyte/multibyte string distinction |
| `tests/parity_defvar_init_and_startup_buffers.rs:83` inserting into `*Messages*` | `"hi"` | `(buffer-read-only #<buffer *Messages*>)` | pin kept, relabelled; `buffer-read-only` is bound here but unenforced |

The macroexpand file also carried a stale *provenance* note quoting only the
first arm of subr.el's `when` and calling it the whole definition — which is what
made the fabricated value look derivable. Corrected.

Stale doc claims, each re-measured and corrected in place:

- `BUGS.md` R3-A claimed the named-character escape was fixed; `?\N{U+41}` is 65
  in both, but `?\N{LATIN SMALL LETTER A}` is 97 in Emacs and
  `(unsupported-character-name …)` here — the Unicode name table is not carried.
- `BUGS.md` R5-U's record entry and `CHANGELOG.md`'s copy said `mapcar` signals
  `sequencep` for a record. It does here; Emacs does not.
- "Still open after round 9" listed `string-version-lessp`'s ordering; round 10's
  `filevercmp` port closed it and the list was never updated. Both engines now
  answer `t` for the cited probe.
- "Still open after round 11" listed `(make-symbol "")` printing `\#\#`. Both
  engines print `##`.
- Round 17's "still open" listed `buffer-file-name` as void. It is bound and
  answers `nil`, as Emacs's does in batch. `buffer-modified-p` really is void.
- Round 16's note on `examples/char-syntax-tables.el` said the example "passes
  under `emacs -Q --batch -l`". It **fails** — see below.
- `README.md`'s `condition-case` example showed `arith-error`'s data as
  `(arith-error division by zero)`. It is `(arith-error)`; that string is the
  *message*, never the data.

Twenty `/// Port of` doc comments name a concrete C function. Every one was read
against its body and twelve were probed behaviorally. **No stub, no rename, no
body that fails to implement the function it names.** One deviation is
self-declared at `src/builtins.rs:5027`: `decode-char` for a charset Emacs
registers but this tree does not takes the unknown-charset path, so
`(decode-char 'japanese-jisx0208 13185)` signals `charsetp` where Emacs answers
nil. The adjacent phrase "exactly as Emacs does for an unknown charset" is true
only for genuinely unknown names.

## Round 19 — what the frontend hardcodes about Emacs

Reference: **GNU Emacs 30.2** (`/opt/homebrew/bin/emacs`, `emacs --version` →
`GNU Emacs 30.2`). Entry points measured: `emacs -Q --batch --eval '(prin1 FORM)'`
against `elisp -e 'FORM'`, and `emacs -Q --batch -l FILE` against `elisp FILE`
for the ERT examples. Emacs's own Lisp sources are on disk at
`/opt/homebrew/Cellar/emacs/30.2_2/share/emacs/30.2/lisp/` (1,622 `*.el.gz`); the
C sources are not, so C-level literals were checked against
`strings -a -n 6 /opt/homebrew/Cellar/emacs/30.2_2/bin/emacs-30.2` (4,856
strings) and `etc/DOC`.

### R19-A. Advising a Rust subr corrupted it process-wide — ✅ FIXED

Round 18's worst open item, and the root cause is not in `nadvice.el` at all.
`(advice-add 'car :filter-return #'1+)` did not merely fail; it left `car`
broken for the rest of the process, and `(symbol-function 'car)` raised the same
error:

```text
error: wrong-type-argument: number-or-marker-p #[nil ((get v 'defalias-fset-function))
       ((v . car) (nf . #<subr car>) (f . #<subr car>) … (function . 1+))]
```

That closure is the `gv-ref` *getter* for the `(get symbol 'defalias-fset-function)`
place. `advice-add` advises the symbol's function cell first and only then calls
`(add-function :around (get symbol 'defalias-fset-function) …)`; `gv-deref` is
`(funcall (car ref))`, so by that point `car` was the advised `car` and the
getter closure went to `1+`.

**Emacs does not have this problem because its preloaded Lisp is byte-compiled**,
and the byte compiler turns a call to one of ~80 primitives into an opcode that
calls the C function directly and never consults the function cell. elisprs's
prelude is the same layer of Lisp and had been lowered as ordinary symbol calls.

The open-code set was measured rather than guessed — `bytecode.c`'s opcode table
is not in the installed tree, and disassembling is ambiguous (the compiler also
*source*-inlines `error`, `add-to-list`, `eql`, …). The probe asks the question
that actually matters: byte-compile `(lambda (a…) (NAME a…))`, `advice-add` NAME
with an `:around` that sets a flag, call it, read the flag.

| verdict | count | examples |
| --- | --- | --- |
| advice does NOT fire from byte-compiled code | 82 | `car` `cdr` `nth` `memq` `aref` `length` `+` `=` `list` `concat` `substring` `funcall` `insert` `goto-char` `point` `upcase` `string=` … |
| advice DOES fire | 30 | `assoc` `eql` `safe-length` `symbol-function` `set` `append` `vectorp` `functionp` `boundp` `put` `format` `message` `intern` `vector` `signal` `error` `mapcar` `beginning-of-line` … |

`compiler::OPEN_CODED` is exactly the first list. It applies **only while the
prelude is being lowered** (`host::prelude_compiling`), because a user's
*interpreted* `defun` in Emacs does honour advice on `car` — measured:
`(progn (defun my-g (x) (car x)) (advice-add 'car :filter-return #'1+) (my-g '(1 2)))`
is `2` in both engines now. Where the name is open-coded the compiler loads the
subr *value* as the call's operator instead of the symbol, which is what the
opcode does.

```text
(advice-add 'car :filter-return #'1+) then (car '(1 2))        emacs 2        elisp 2
… (list (car '(1 2)) (cdr '(1 2)) (nth 0 '(5 6)) (assq 'a …))  emacs (2 (2) 5 (a . 1))  elisp same
(advice-add 'length :filter-return #'1+) (length "abc")        emacs 4        elisp 4
(advice-remove 'car #'1+) (car '(1 2))                         emacs 1        elisp 1
(advice-add 'message :filter-return #'upcase) (message "hi")   emacs "HI"     elisp "HI"
```

Cold/warm regression (`~/.elisprs/scripts.rkyv` removed, then two more runs):
identical on all three, and `char-syntax`/`buffer-name` still answer 95 and
`*scratch*` on both paths.

### R19-B. Hardcoded-reference-string audit

776 candidate literals extracted from `src/` (373 Rust message literals, 111
`prelude.rs` `error`/`user-error` strings, 42 `define-error` messages, 250
prelude docstring first lines); **751 checked** against the Lisp corpus, the
binary's string table or `etc/DOC`, of which **131 were additionally executed
side by side**. **40 sites / 30 distinct texts were wrong.** Every one was
re-measured independently before being touched; **35 of 35 re-measurements
reproduced**. Fixed this round:

| what | was | Emacs 30.2 |
| --- | --- | --- |
| `oclosure--get`/`--set`/`--copy`/`--fix-type` (4 sites) | `(Wrong\ type\ argument "closurep")` | `(cl-assertion-failed (closurep oclosure))` |
| `read "("` / `"[1"` / `"\"ab"` / `"?"` (11 sites) | `(error "unclosed list")` … | `(end-of-file)` |
| `read ")"` / `"]"` | `(error "unexpected )")` | `(invalid-read-syntax ")")` |
| `read "#z"` / `"#"` / `"(#)"` | the *symbol* `\#z` | `(invalid-read-syntax "#z")` |
| `read "#&3"` | `(error "expected packed string …")` | `(invalid-read-syntax "#&")` |
| `read "##"` | symbol named `##` | the interned empty-name symbol |
| `read "#:foo"` | symbol named `#:foo` | an *uninterned* symbol named `foo` |
| `setf 5` / `cl-incf 5` (3 sites, two disagreeing texts) | `(error "setf: unsupported place: %S")` / `(error "setf: unsupported place %S")` | `(gv-invalid-place 5)` |
| `define-error 'cyclic-variable-indirection` | `"Cyclic variable indirection"` | `"Symbol's chain of variable indirections contains a loop"` |
| `(defvaralias 'q1 'q1)` data | `(cyclic-variable-indirection "q1")` | `(cyclic-variable-indirection q1)` |
| `char-table-range` / `set-char-table-range` (3 sites) | `'char-table-range'` | `‘char-table-range’` |
| `setcar` `setcdr` `unintern` `gethash`/`puthash`/`remhash` `buffer-local-value` | `(wrong-type-argument consp)` — no offender | `(wrong-type-argument consp 5)` |
| `goto-char` | `integerp` | `integer-or-marker-p`, and it returns POSITION *as given* (a marker stays the marker) |
| `forward-char` / `backward-char` | `integerp`, and a float/marker was silently accepted | `fixnump` |
| `char-equal` | `integerp`, and `1.5`/`-1`/`#x400000`/a marker were accepted | `characterp` |
| `make-char-table` with a bad `char-table-extra-slots` | `(error "Invalid number of extra slots")` — absent from every Emacs corpus | `(args-out-of-range 99 nil)` |
| `pcase-exhaustive` | `No clause matching 5` | `No clause matching ‘5’` |
| `map-put!` on a growing alist | `(error "Cannot modify map in-place: …")` | `(map-not-inplace ((1 . 2)))` |
| `rx` (5 texts) | `rx: unknown form %S` … | `Unknown rx form ‘zzz’`, `Unknown rx symbol ‘zzz’`, `Unknown rx syntax name ‘zzz’`, `Bad rx expression: %S`, `Bad rx operator ‘97’`, `Illegal argument to rx ‘not’: %S` |
| `(rx-to-string '(not 5))` | signalled | `"[^\5]"` — `(not CHAR)` is legal |
| `fset` on a non-symbol | `(fset "not a symbol")` | `(wrong-type-argument symbolp 5)` |
| `(get-buffer-create "")` / `(generate-new-buffer "")` | made a buffer named `""` | `(error "Empty string for buffer name is not allowed")` |
| `(format "%")` / `(format "abc%")` | returned `"%"` / `"abc%"` | `(error "Format string ends in middle of format specifier")` |
| `(buffer-substring 1 999)` | clamped, answered the whole buffer | `(args-out-of-range #<buffer zb> 1 999)` |
| `(replace-match "x")` with stale match data | **panicked the interpreter thread** (`range start index 8 out of range for slice of length 3`) | `(args-out-of-range …)` |
| `(replace-match "X" nil nil "abc" 5)` | `(args-out-of-range no such subexpression)` | `(error "replace-match subexpression does not exist" 5)` |

Two structural repairs came out of it. `make_error_object` now re-reads DATA as
values for `cl-assertion-failed` and `cyclic-variable-indirection` as well; and
`ElispHost::signal_wrong_type` carries the offending value as an **object**
rather than rendering it into the message — a marker, buffer or closure prints
as `#<…>` / `#[…]`, which the reader rejects, so the datum used to be dropped
entirely and the condition came back as `(wrong-type-argument fixnump)` with no
offender.

The round's named defect shape — an older wording frozen in source while a
sibling path emits the current one — appears three times: the four
`Wrong type argument: closurep` sites next to ~40 correct
`wrong-type-argument: PRED VALUE` sentinels; `reader.rs:210`/`:215` emitting
`invalid-read-syntax:` while nine sibling branches emitted lowercase prose; and
the two `setf` paths that disagreed *with each other* over a colon while
`gv-get` three thousand lines away already signalled `gv-invalid-place`.

**Verified correct, against expectation:** 41 of 42 `define-error` messages; 83
of 111 prelude `error` strings appear verbatim in Emacs 30.2's own sources; every
printed form (`#<subr car>`, `#[(x) (x) (t)]`, `#s(hash-table)`, `##`,
`#<marker in no buffer>`, `#&3""`); and
`"Memory exhausted--use C-x s then exit and restart Emacs"`, which *looks* like
frozen pre-substitution text (the binary only contains the `M-x
save-some-buffers` template) but is what `substitute-command-keys` produces at
run time.

### R19-C. Name-lookalike mapping sweep

| family | probes | disagreed | note |
| --- | --- | --- | --- |
| `/` `%` `mod` on negatives, floats, zero divisors, bignums, `most-negative-fixnum` | 50 | 0 | `%` truncates, `mod` floors — both confirmed, including `(mod -7 2)`=1 / `(% -7 2)`=-1 and the bignum and infinity cases |
| `round`/`truncate`/`floor`/`ceiling`, with and without a divisor, plus `fround`&co | 58 | 0 | half-to-even confirmed at `.5` for both signs and through a divisor |
| `abs` at `most-negative-fixnum`, `-0.0`, NaN, bignum; `max`/`min` on NaN and mixed int/float | 39 | 0 | `(abs most-negative-fixnum)` promotes to a bignum in both |
| `string-lessp` / `string>` / `compare-strings` / `string-distance` / sorting, incl. non-ASCII and embedded NUL | 40 | 0 | |
| `string-to-number` prefix parsing and BASE | 74 | 3 → 0 | see below |
| float printing shortest-round-trip (hand-picked corners) | 30 | 0 | |
| float printing, 4,000 random literals through `number-to-string` | 4,000 | 0 | seeded `srand(6)`, mantissa 1–17 digits, exponent −20…+20 |
| `upcase`/`downcase` as **strings** over the BMP (1–0xD7FF) | 55,295 | 19 | |
| `upcase`/`downcase` as **strings** over the SMP (0x10000–0x1FFFF) | 65,536 | 94 | |

The `string-to-number` failures were real and are fixed:

- **Leading whitespace.** Emacs skips exactly SPC and TAB. `trim_start` skipped
  the whole Unicode set, so `(string-to-number "\n12")` answered 12 where Emacs
  answers 0 — likewise `\r`, `\f`, `\v`, U+00A0 and U+3000.
- **BASE is `CHECK_FIXNUM`.** `(string-to-number "1" 'a)` said `integerp`, not
  `fixnump`; `(string-to-number "1" 2.0)` *truncated the float to base 2* and
  answered 1; a bignum and a marker were likewise mis-typed.

The case sweep confirms the string forms behave exactly like the character forms
already recorded in R18-G: the diverging code points are **the same 19**, set
for set (`comm -3` over the two sorted lists is empty), and they are the
Unicode-table-lag set, not a lookalike. Notably absent from the diff are the
full-case-mapping traps — `(upcase "ß")` is `(83 83)`, `(downcase "İ")` is
`(105 775)`, `(upcase "ΐ")` is `(921 776 769)` — identical in both engines, so
elisprs is not falling through to Rust's simple per-`char` mapping.

### R19-D. ERT ran tests in definition order; Emacs runs them by name — ✅ FIXED

Ten deliberately unsorted names:

```text
defined: q7 b2 z9 a1 m5 c3 y8 d4 x6 e0
emacs:   a1 b2 c3 d4 e0 m5 q7 x6 y8 z9
elisprs: q7 b2 z9 a1 m5 c3 y8 d4 x6 e0   (before)
```

This is not cosmetic: it let an example test depend on an earlier test's side
effects and pass here while failing under `emacs -Q --batch -l`.
`examples/script-demo.el`'s cleanup test was exactly that, and it is now
self-sufficient.

### R19-F. ERT's `with-temp-buffer` wrapping — ✅ FIXED, and measured

Round 18 declined this because measuring the blast radius meant a
`cargo test --test examples` run, twice, at ~70 minutes each. That estimate was
right about the cost and wrong about the cause: the ~60 s per example is the
**rkyv cache write**, not the evaluation. `ELISPRS_CACHE=0` takes one example
from ~15 s (cold, with a 238 MB shard to rewrite) to **3.1 s**, so the whole gate
— exit status, a `Ran N tests:` summary, `ran == declared`, `unexpected == 0`,
not-all-skipped, i.e. every check `tests/examples.rs` makes — runs in about four
minutes:

```text
$ ELISPRS_CACHE=0 sweep.sh          # all 71 examples, the examples.rs checks
### examples=71 failing=0
```

So the item is landed measured, not blind. `ert--run-test-internal` (ert.el:796)
wraps the body in `(with-temp-buffer (save-window-excursion …))`, and both
engines now answer:

```text
top   buf="*scratch*"  (char-syntax ?.)=95
body  buf=" *temp*"    (char-syntax ?.)=46
```

Exactly one example moved: `examples/char-syntax-tables.el`, the one round 18
named. Its pin was `?_` — the *scratch* value — and **GNU Emacs 30.2 fails that
assertion today**:

```text
:form (equal (119 119 32 46 40 95) (119 119 32 95 40 95))
(list-elt 3 (different-atoms (46 "#x2e" "?.") (95 "#x5f" "?_")))
```

The pin is corrected to `?.`, with the buffer name and the *scratch* value
pinned alongside it so the two tables still cannot collapse. Both engines now
run that example 11/11.

The cache paths are covered by two new tests in `tests/cache_heap_image.rs`
(open-coded-subr advice, and ERT's ordering + temp buffer), each asserting the
cold value against Emacs and then `warm == cold`. Verified independently over
three consecutive runs of one script on a fresh cache.

### R19-E. Assertions that could not fail

Swept 45 `tests/*.rs` files (672 `#[test]` fns, 3,633 assertion macros, all 42
bare `assert!`s read individually) and 71 `examples/*.el` (400 `ert-deftest`,
1,470 `should` forms). Zero hits for `assert!(true)`, `is_ok() || is_err()`,
`len() >= 0`, `assert_eq!(x, x)`, or a helper that swallows a failure — every
shared helper panics. Nine assertions were strengthened; none deleted:

| site | why it could not fail | now |
| --- | --- | --- |
| `examples/temporary-file-directory.el` | the whole body sat inside `(when tmp …)`; with `TMPDIR` unset — every container CI image — it ran **zero** `should` forms and reported PASS, so a hardcoded `"/tmp/"` was invisible | `skip-unless`, so the harness counts a skip, plus a `file-directory-p` assertion that runs on both branches |
| `examples/script-demo.el:64` | `(should t)` after deleting two files: a `delete-file` that no-opped, or a wrong path so nothing was ever deleted, passed identically | asserts both files exist, deletes, asserts both are gone |
| `examples/coding-systems.el` | expected value was `(aref (coding-system-eol-type cs) N)` — the very expression the implementation evaluates, so 369 assertions compared the code to itself | expectation spelled from `(coding-system-base cs)`, plus `(should (= checked 123))` so the `when` cannot become a never-taken branch |
| `examples/secure-hash-algorithms.el` | `(secure-hash 'sha256 "aabcd" 1 4)` compared against `(secure-hash 'sha256 "abc")` — a `secure-hash` ignoring its STRING passed; sha256 was the one algorithm never pinned to a literal | both pinned to the FIPS-180 digest |
| `examples/version-compare.el` | four untyped `should-error`s under a docstring naming a distinction they cannot observe | pinned to the four exact condition objects |
| `examples/byte-run-defs.el` (2) | two *different* rejections both checked as "some error" | pinned to Emacs's exact strings |
| `examples/prelude-audit.el` | untyped `should-error` on `(number-sequence 1 10 0)` | pinned to `"The increment can not be zero"` |
| `examples/stdlib.el` | `(should (string= "ab" "ab"))` with no negative case: a `string=` returning t unconditionally passed | negatives added, plus the symbol-name case |
| `tests/intercepts.rs:122` | `>= 2` on a counter whose whole point is that the guard stops over-firing; 4, 8, 40 all passed | `assert_eq!(out, "2")` |
| `tests/dap_integration.rs` (3) | three "never stops" tests asserted only `terminated` + stdout; `run_to_end` *discards* a `stopped` event, so an adapter announcing a bogus stop was indistinguishable | a `stops_seen` counter on the session, asserted `== 0`, `== 1`, `== 2` |
| `tests/ffi.rs` (2) | two of three FFI tests returned silently with no output, so a green run could not be told from a suite that never ran | a named skip that prints, and fails outright under `ELISPRS_REQUIRE_RUSTC=1` |

### Still open after round 19, with the evidence

- **`(match-data)` at startup differs.** Emacs answers `(0 3)`, elisprs `(9 10)`
  — each an artifact of its own startup. It is observable through
  `replace-match` with no intervening search: `(replace-match "x" nil nil "ab")`
  is `(args-out-of-range 0 3)` there and `(args-out-of-range 9 10)` here (both
  signal now; before this round elisprs panicked). Pinning Emacs's pair would be
  freezing an artifact, so it is recorded instead.
- **`(read "#[1 2]")`** is `(invalid-read-syntax "#[")` here and
  `(invalid-read-syntax "Invalid byte-code object")` in Emacs: elisprs has no
  reader for `#[…]` at all, even though it *prints* closures in that syntax.
- **`(read "# ")`** loses the trailing space from the datum (`"#"` vs `"# "`) —
  `make_error_object` trims the rendered message.
- **`(car-safe)`** reports the prelude closure where Emacs reports
  `#<subr car-safe>`; `car-safe` is Lisp here and C there.
- **`(kbd "C-")`** is `[C-]` here, `"C-"` in Emacs.
- **A macroexpansion-time signal escapes an enclosing `condition-case`.**
  `(condition-case e (cl-incf 5) (error e))` catches `(gv-invalid-place 5)` in
  Emacs; here the expansion runs before the handler is established and the error
  reaches top level. The *condition* is right now; the timing is not.
- **`condition-case` matches a handler symbol that carries no
  `error-conditions`.** `(condition-case nil (signal 'my-err '(1 2)) (my-err
  'caught) (t 'top))` is `top` in Emacs and `caught` here.
- **`(pcase nil (nil 'n))`** answers `n` here; Emacs signals
  `Unknown pattern ‘nil’`.
- **`(regexp-opt '("a" "b"))`** is `"[ab]"` in Emacs and `"\\(?:a\\|b\\)"` here.
- **`unibyte-string` is void.**
- **`%x` / `%X` / `%Ec` / `%EX` / `%Ex` / `%Om` / `%Od`** in
  `format-time-string`, and `locale-info`, `system-time-locale`,
  `system-messages-locale`, `locale-coding-system` — see R18-E.
- **61 prelude docstring first lines do not match Emacs's**, but nothing can
  print them: `documentation`, `describe-function` and `documentation-property`
  are all void here. Latent, not observable.

### Still open after round 18, with the evidence

- **`ert` runs a test body in the current buffer; Emacs runs it in ` *temp*`.**
  `ert--run-test-internal` (ert.el:796) wraps the body in
  `(with-temp-buffer (save-window-excursion …))`. Measured:

  ```text
  emacs:   TOP buf="*scratch*" cs.=95   BODY buf=" *temp*"  cs.=46
  elisprs: TOP buf="*scratch*" cs.=95   BODY buf="*scratch*" cs.=95
  ```

  The fix is two lines. It is declined this round because it changes the current
  buffer for every `ert-deftest` body in all 71 examples, and measuring that
  blast radius costs a full `cargo test --test examples` run (~70 minutes at ~60
  seconds per example, dominated by the rkyv shard, not by evaluation) — twice,
  for a before and an after. Landing it blind could break the example gate.
  `examples/char-syntax-tables.el` is the one example known to depend on it, and
  its pinned `95` is wrong in the same place: Emacs fails that test.
  **Closed in round 19 — see R19-F.** The 70-minute figure was the rkyv cache
  write, not the evaluation: with `ELISPRS_CACHE=0` the whole 71-example gate
  runs in about four minutes, so the change was landed measured.
- **Advising a Rust subr corrupts it.** Closed in round 19 — see R19-A. The
  claim in `README.md`, `CHANGELOG.md` and R5-U that the combinators are
  verified against 30.2 was true only of the `defun` case until then.
- **`condition-case` matches a handler symbol that carries no
  `error-conditions`.** `(condition-case nil (signal 'my-err '(1 2)) (my-err
  'caught) (t 'top))` is `top` in Emacs — `my-err` has no condition list, so the
  handler cannot match — and `caught` here.
- **`(pcase nil (nil 'n))`** answers `n` here; Emacs signals
  `Unknown pattern ‘nil’`.
- **`(regexp-opt '("a" "b"))`** is `"[ab]"` in Emacs and
  `"\\(?:a\\|b\\)"` here.
- **`unibyte-string` is void**, which is what `BUGS.md`'s round-13 note on
  `(string-width (unibyte-string 200))` actually measures.
- **`%x` / `%X` / `%Ec` / `%EX` / `%Ex` / `%Om` / `%Od`** in
  `format-time-string`, and `locale-info`, `system-time-locale`,
  `system-messages-locale`, `locale-coding-system` — see R18-E.
- **README's subr count** was given as "~90" in one place and "~80" in another,
  both stale. Round 19 removed both rather than typing a third: a hand-kept
  count goes stale again, so README names the one-liner that computes it.

---

## Round 20 — the surface the fuzz corpus never generated

Round 19 closed the areas the harnesses could see. This round started from the
other end: enumerate the registered subrs (`grep -oE '^\s+s\("([^"]+)"' src/builtins.rs`),
diff that against the names `scripts/fuzz/gen.el` can produce, and drive the
difference through the *existing* harness with `fuzz_parity.sh -c`. Everything
below was reproduced against `emacs -Q --batch` on GNU Emacs 30.2 before it was
touched, and the corpus generator now covers the area permanently.

### R20-A — `\(?N:RE\)` named a group that was not the group Emacs names

elisprs compiles elisp regexps to `fancy_regex`, which has no explicit-numbering
syntax and numbers capture groups positionally. The translator dropped the `N:`
and emitted a plain `(`, on the assumption that explicit numbers are always
sequential. `regex-emacs.c` sets `regnum = N`, so counting *continues from
N + 1*:

```text
(progn (string-match "\\(?2:a\\)" "a") (match-data))
  emacs: (0 1 nil nil 0 1)      elisp: (0 1 0 1)
(progn (string-match "\\(?5:a\\)\\(b\\)" "ab") (match-data))
  emacs: (0 2 nil nil nil nil nil nil nil nil 0 1 1 2)
  elisp: (0 2 0 1 1 2)
(replace-regexp-in-string "\\(?2:a\\)" "[\\2]" "a")
  emacs: "[a]"                  elisp: "[]"
```

`regexp::translate_groups` now reports the Emacs number of every emitted group
and `run_match` scatters the spans onto them; two groups sharing a number share
one register, so a branch that did not match cannot erase one that did. `\(?0:`
and `\(?i:` now report Emacs's `(invalid-regexp "Invalid regular expression")`
instead of `fancy_regex`'s parser text. Tests:
`tests/parity_explicit_group_numbers.rs`.

### R20-B — special forms had no function cell

In Emacs `if`, `let`, `progn` … are ordinary subrs whose `max_args` is
`UNEVALLED`. elisprs lowers all of them in the compiler and had no function cell
for any of them, so every introspective question about one answered as though it
were undefined:

```text
(fboundp 'if)                    emacs: t            elisp: nil
(symbol-function 'if)            emacs: #<subr if>   elisp: nil
(subr-name (symbol-function 'if)) emacs: "if"        elisp: (wrong-type-argument subrp nil)
(special-form-p (symbol-function 'if)) emacs: t      elisp: nil
(funcall 'if 1 2)  emacs: (invalid-function #<subr if>)  elisp: (void-function if)
```

The cell goes in the host's introspection side table, not the symbol's real
function cell: `(functionp 'if)` is nil in Emacs, and resolving `if` to something
callable would make it `t`. `host::call_function` refuses the call up front the
way Emacs's `funcall` refuses an `UNEVALLED` subr, and the `invalid-function`
datum carries the subr object rather than its printed text. Tests:
`tests/parity_special_form_cells.rs`.

### R20-C — a warm cache lost the introspection cells

The same side table is where `when`/`unless` register the `(macro . FUNCTION)`
pair round 17 added. It is host state outside the arena, so the heap image never
carried it and a cache hit — which skips the prelude that registers it — came
back with nothing:

```text
$ elisp script.el     # cold: (t t (macro . #[(cond &rest body) …]))
$ elisp script.el     # warm: (nil t nil)
```

`macrop` was right on both runs (it reads a name table), which is what made the
split show up as two answers about the same symbol disagreeing. Shard format v8
adds `Entry::introspection_cells`. Test: `warm_cache_keeps_the_introspection_function_cells`
in `tests/cache_heap_image.rs`.

### R20-D — encoders, decoders and the checks around them

- **base64 encoded the UTF-8 expansion, not the bytes.** Emacs encodes one byte
  per character; `(base64-encode-string "\303\251")` was `"w4PCqQ=="` against
  Emacs's `"w6k="`, and did not round-trip through `base64-decode-string`, which
  already decoded one character per byte. A character above 255 now signals
  `(error "Multibyte character in data for base64 encoding")` as Emacs does.
- **The decoder read the input as a bit stream.** `"YWJ"`, `"YWJj="`, `"="`,
  `"===="`, `"A==="`, `"AB=C"` and `"-_-_"` all decoded silently; every one is
  `(error "Invalid base64 data")` in Emacs. The padded form is now whole
  quadruples over the `+/` alphabet with trailing-only `=`, and the BASE64URL
  form allows a short final group but still rejects a misplaced `=`.
- **`url-unhex-string` decoded UTF-8.** `(url-unhex-string "%CE%B1")` came back
  as one character (945) rather than two (206 177), and `(url-unhex-string
  "αβγ")` — which has no escape at all — came back six characters long. It is
  character-wise now: an escape names one byte, everything else passes through.
- **`url-hexify-string` required a string.** Emacs's is a `mapconcat`, so it
  takes any sequence: `[1 2]` is `"%01%02"` and nil is `""`.
- **`secure-hash` reported its own message** for an unknown algorithm instead of
  Emacs's `(error "Invalid algorithm arg: bogus")`, and the digests' START/END
  indexed *characters* and were clamped. They are byte offsets into the encoded
  text, must be integers, count from the end when negative, and are
  `(args-out-of-range OBJECT START END)` outside — `(md5 "abc" 5 nil)` used to
  answer the digest of `""`.

Tests: `tests/parity_encoding_and_char_checks.rs`,
`tests/parity_numeric_and_time_checks.rs`.

### R20-E — argument checks that named the wrong predicate

Emacs's choice of predicate is part of the contract and elisp code reads it.

| form | emacs | elisprs (before) |
| --- | --- | --- |
| `(string "a")` | `(wrong-type-argument characterp "a")` | `(wrong-type-argument integerp "a")` |
| `(format "%c" -1)` | `(wrong-type-argument characterp -1)` | `""` |
| `(copysign 1 2.0)` | `(wrong-type-argument floatp 1)` | `1.0` |
| `(lsh "" 6)` | `(wrong-type-argument number-or-marker-p "")` | `(wrong-type-argument integerp "")` |
| `(atan -2 'car)` | `(wrong-type-argument numberp car)` | `(wrong-type-argument number-or-marker-p car)` |
| `(member-ignore-case "a" 1.5)` | `(wrong-type-argument listp 1.5)` | `nil` |
| `(upcase (symbol-function '+))` | `(wrong-type-argument char-or-string-p #<subr +>)` | `(wrong-type-argument char-or-string-p)` |

The last one is the pattern round 16 named: a datum with no read syntax has to
travel as the object, because rendering it into the message and re-reading it
drops it. `lsh` is the subtle one — VALUE takes `CHECK_NUMBER` and COUNT takes
`CHECK_INTEGER`, so the two operands report *different* predicates and a float
VALUE reports the second.

### R20-F — `logb`, the time ZONE, `end-of-file`, and `intern`

- **`(logb 2305843009213693951)`** answered 61; Emacs answers 60. The integer
  went through `f64` first and 2^61-1 rounds *up* to 2^61. It is exact now (the
  bit length of |N| minus one), and a NaN passes through with its own sign and
  payload rather than being rebuilt: `(logb -0.0e+NaN)` is `-0.0e+NaN`.
- **ZONE was never validated.** A float, a vector, a one-element list and any
  symbol other than `wall` are all
  `(error "Invalid time zone specification" ZONE)`; elisprs accepted them and
  read them as UTC. `wall` itself means *local* time and was being read as UTC
  too.
- **A bool-vector's packed bytes ignored `print-escape-control-characters`.**
  `(let ((print-escape-control-characters t)) (prin1-to-string (make-bool-vector
  4 nil)))` is `"#&4\"\\0\""` in Emacs and emitted a raw NUL here; the flag was
  applied to plain strings only, not to the `#&N"…"` payload, which goes through
  the same print.c string rules.
- **`end-of-file` dropped its datum.** `end_of_file_error` (lread.c) signals it
  with `load-true-file-name` when there is one, so a truncated `read` inside a
  loaded file is `(end-of-file "/path/to/file.el")` and only a bare `--eval` is
  `(end-of-file)`. Test: `tests/parity_end_of_file_data.rs`.
  `examples/error-data.el` pinned the empty `(end-of-file)` here and claimed to be
  oracle-verified; `emacs -Q --batch -l examples/error-data.el` fails that
  assertion, so the example was corrected to the shape Emacs actually produces
  (both engines pass it now).
- **`(intern "nil")` built a new symbol** that printed as `nil`, was `symbolp`,
  and was not `eq` to nil — so `(and (intern "nil") 1)` answered 1. `nil` and
  `t` are already in the global obarray in Emacs. Same root as
  `(intern-soft t)` answering nil and `(indirect-function t)` answering `t`
  instead of nil: they are symbols in Emacs and `Value::Undef`/`Value::Bool`
  here.

### Corpus coverage added

`scripts/fuzz/gen.el` gained the hashes, the base64 and URL encoders, the float
library beyond the elementary functions, function introspection, the character
predicates, the mutable arrays, bool-vectors, the time formatters and
`read-from-string` — with bounded pools for the slots whose meaning nesting or
chaos-filling would destroy (`fname`, `algo`, `b64`, `astr`, `bstr`, `tfmt`,
`time`, `bv`, `freshvec`). Nine seeds × 2000 forms now report 0–2 divergences,
all of them listed below.

### Still open after round 20

- **No unibyte string flag.** elisprs stores every string as characters, so it
  cannot tell Emacs's `"\303\251"` (two raw bytes, encodable) from `"é"` (one
  multibyte character, rejected). The *values* agree — `string-to-list` matches
  on both sides — but Emacs prints a unibyte string's bytes as octal escapes and
  elisprs prints the characters, so `(secure-hash 'sha256 "abc" nil nil t)`,
  `(url-unhex-string "%CE%B1")` and any base64 decode above 127 differ in
  `prin1` output only. `multibyte-string-p` is unconditionally `t` here. This is
  the substrate for `base64-encode-string` rejecting a Latin-1 character, which
  is why the fuzz pool for the encoders is ASCII.
- **Strings are not mutable arrays.** `Value::Str` is an `Arc<String>` with no
  identity, so `(aset "abc" 0 ?Z)` and `(fillarray (copy-sequence "abc") ?z)`
  signal `(wrong-type-argument arrayp …)` where Emacs mutates in place. Closing
  it means a heap `Obj::Str` with identity.
- **`sxhash-equal` is not Emacs's hash.** `(sxhash-equal "abc")` is 8059383
  there and 302266944369876780 here. Emacs's value for a *symbol* is derived
  from its address, so the function is not portable as a whole; only the
  string/number/list cases could be ported and they have no caller that depends
  on the exact number.
- **`(fboundp 'lambda)` / `'defun` / `'defmacro`** are `t` in Emacs and nil here.
  Giving them cells needs their real `subr.el` / `byte-run.el` macro
  definitions; writing approximations would put a body in `symbol-function` that
  is not the one Emacs has.
- **`symbol-function` of anything Emacs defines in Lisp** answers a byte-code
  object there and a source closure here. elisprs has no byte compiler; this is
  why the fuzz corpus's function-name pool is C-level only.
- **`(md5 '(1 2))`'s error data.** `(error "Invalid object argument" 1 2)` in
  Emacs — a proper list is spliced into the data, an improper one is not, and
  `nil` arrives as the *string* `"nil"`. No rule fitting all four measurements
  was found without the C source, so the datum is `("Invalid object argument"
  OBJECT)` here, which matches every scalar, symbol, vector and hash-table case.
- **`intern-soft` after a long corpus.** `(intern-soft "!")` answers `!` here and
  nil in Emacs at index 1788 of `bash scripts/fuzz_parity.sh -n 2000 -s 99`, but
  the form is nil under both engines in isolation and no `(intern "!")` precedes
  it in the corpus. Something earlier in a 2000-form run puts the name in the
  obarray; the bisection did not converge on a single form.
- **`,x` reads as `(unquote x)`, not `(\, x)`.** Emacs's reader builds a list
  whose head is the symbol named `,`, so `(read-from-string "Hello, World" 5)`
  prints as `((\, World) . 12)` there and `((unquote World) . 12)` here.
- **`(ash 0 2305843009213693951)`** is `(overflow-error)` in Emacs and `0` here;
  `(seq-empty-p (cons 1 2))` and `(seq-elt (append '("") 'sym) 2)` still differ
  in their error datum; a closure's printed form inside
  `wrong-number-of-arguments` carries its captured environment where Emacs's
  byte-code object carries `(t)`.

---

## Round 21 — object identity, the hash table's slot model, and the compiled-regexp cache

Reference: **GNU Emacs 30.2** (`/opt/homebrew/bin/emacs`). Every form below was
run under both engines through the same driver (`scripts/fuzz/drive.el` shape:
one form per line, `=VALUE` or `!ERROR`), plus direct
`emacs -Q --batch --eval '(prin1 FORM)'` for the individual measurements.

### R21-A. `eq` had no object identity for strings — ✅ FIXED

`el_eq` answered `t` for two strings only when both were empty, so a string was
never `eq` to *itself*:

```text
                                        emacs 30.2      elisprs (before)
(let ((s "abc")) (eq s s))              t               nil
(let ((s "abc")) (eql s s))             t               nil
(let ((s "abc")) (memq s (list s)))     ("abc")         nil
(let ((s "abc")) (assq s (list (cons s 1))))  ("abc" . 1)   nil
(let ((s "ab"))  (delq s (list s 1)))   (1)             ("ab" 1)
```

`Value::Str` is an `Arc<String>`, and every construction Emacs calls a fresh
object allocates its own `Arc`, so pointer identity *is* the object identity
`eq` compares. The empty string keeps its own clause: Emacs shares one
`empty_unibyte_string` (alloc.c), so `(eq "" "")` stays `t`.

### R21-B. `copy-sequence` returned its argument — ✅ FIXED

For a string or a vector, `copy-sequence` answered `seq` itself. That is not
only an identity gap; the "copy" aliased the original:

```text
(let* ((v (vector 1 2)) (c (copy-sequence v))) (aset c 0 9) (list v c))
  emacs 30.2   ([1 2] [9 2])
  elisprs      ([9 2] [9 2])
```

A string now copies through `substring` (which carries its text properties, as
Emacs's `copy-sequence` does) and a vector through `vconcat`. `copy-tree` grew
its VECTORS-AND-RECORDS argument at the same time (subr.el:877).

### R21-C. A hash table's slot order is observable — ✅ FIXED

Emacs stores entries in a slot vector plus a free list (`struct
Lisp_Hash_Table`, fns.c). `remhash` frees a slot and the next `puthash` reuses
the most recently freed one, and `maphash`, the `#s(hash-table …)` printer and
`hash-table-keys` all walk slots in index order:

```text
(let ((h (make-hash-table)))
  (dotimes (i 5) (puthash i i h))
  (remhash 2 h) (puthash 9 9 h)
  (let (acc) (maphash (lambda (k _v) (push k acc)) h) (nreverse acc)))

  emacs 30.2   (0 1 9 3 4)      ; 9 took the slot 2 freed
  elisprs      (0 1 3 4 9)      ; packed vector, so 9 was appended
```

`hash-table-keys`/`hash-table-values` also come back REVERSED, because
subr-x's definitions `push` inside a `maphash` and never `nreverse`:
`(b a)` and `(2 1)` for a table filled `a` then `b`.

`hash-table-size`, `hash-table-weakness`, `hash-table-rehash-size` and
`hash-table-rehash-threshold` were void. `hash-table-size` is the *allocation*
size, whose growth series was measured rather than guessed: 0 → 6 → 24 → 96,
and a `:size N` table jumps to `max(4N, 24)` up to 64 and doubles above it.

### R21-D. `equal` on interpreted closures — ✅ FIXED

An interpreted closure in Emacs *is* its `#[ARGLIST BODY ENV]` structure and
`equal` descends into it. `(equal (lambda () 1) (lambda () 1))` is `t` there and
was `nil` here, which is also why an anonymous hook function could not be
removed — `remove-hook` matches with `member`.

### R21-E. `format-spec` ignored its flag/width/precision syntax — ✅ FIXED

The old implementation substituted `%CHAR` and copied the rest through, so the
spec syntax fell out as literal text:

```text
(format-spec "%-5a|" '((?a . "x")))   emacs "x    |"    elisprs "5a|"
(format-spec "%5a|"  '((?a . "x")))   emacs "    x|"    elisprs "a|"
```

Now a port of format-spec.el, including `insert-and-inherit` (which it needs to
carry FORMAT's text properties onto each substitution) and `format-spec-make`.

### R21-F. The hook API was missing four entry points — ✅ FIXED

`remove-hook`, `run-hook-with-args-until-success`,
`run-hook-with-args-until-failure` and `run-hook-wrapped` all answered
`void-function`.

### R21-G. pcase's `map` and `cl-struct` patterns were absent — ✅ FIXED

elisprs's `pcase` is a hand-written pattern compiler, and neither pattern was in
it: `(pcase '((a . 1)) ((map a) a))` answered
`(error "pcase: unsupported pattern (map a)")` where Emacs answers `1`. That
took `map-let` down with it — map.el:73 is a `pcase-let` over the `map` pattern
— and `mapp` was undefined.

Two details are worth naming because getting either wrong is a silent
divergence rather than an error:

- In `(map (KEY VAR [DEFAULT]))` the KEY and DEFAULT are **evaluated forms**,
  not quoted names, so `(let ((k 'a)) (pcase '((a . 1)) ((map (k v 99)) v)))` is
  `1` and the same form with `k` bound to `z` is `99`.
- `pcase--clause` establishes a clause's binders *around* its tests, so a
  `cl-struct` slot read runs before the type test could reject the value.
  `cl-struct-slot-value` signals on the wrong type, so the reads are guarded by
  the same `cl-typep` the test uses — `(pcase 5 ((cl-struct pt x) x) (_ 'no))`
  has to answer `no`, not raise.

### Still open

- **Strings are immutable.** `aset` on a string signals
  `(wrong-type-argument arrayp "ab")` where Emacs writes the character, and
  `store-substring` is void. `Value::Str` is a shared `Arc<String>`; making it
  writable needs an interior-mutable string object, because
  `Arc::make_mut` would silently break the identity R21-A just established.
- **`eq` on floats.** `(let ((f 1.5)) (eq f f))` is `t` in Emacs and `nil` here.
  `Value::Float` is a machine `f64` with no identity, so the two answers Emacs
  distinguishes — `t` for one object read twice, `nil` for two literals — cannot
  both be produced. `eql` and `equal` on floats are correct.
- **An interpreted closure captures its whole enclosing scope.** Emacs 30 prunes
  a closure's environment to the variables it actually references:

  ```text
  (let ((n 1) (m 2)) (format "%S" (lambda () n)))
    emacs 30.2   "#[nil (n) ((n . 1))]"
    elisprs      "#[nil (n) ((m . 2) (n . 1))]"
  ```

  Visible through `prin1` and through `equal`. Closing it needs a free-variable
  analysis at closure-creation time plus a capture list on the compiled
  template; the whole `Lex` chain is captured today.
- **`define-hash-table-test`** is void, and `make-hash-table :test MY=` falls
  back to `eql`. A user test would have to call back into elisp from
  `hash_eq`/`hash_key`, which run while the host is borrowed.
- **`pcase-lambda`, the explicit `` (\` PAT) `` spelling and compound `cl-type`
  specifiers** are missing: `(funcall (pcase-lambda (`(,a ,b)) (+ a b)) '(1 2))`
  is `3` in Emacs and `(invalid-function (cons a (cons b nil)))` here, and
  `(pcase 3 ((cl-type (integer 0 5)) 'in) (_ 'out))` is `in` there and
  `(wrong-type-argument symbolp (integer 0 5))` here. (The `map` and `cl-struct`
  patterns, `mapp` and `map-let` were closed in this round — see R21-G.)
- **Generators.** `iter-defun`, `iter-lambda`, `iter-next`, `iter-do` and
  `iter-end-of-sequence` are all void; the CPS transform generator.el performs
  has no counterpart here.
- **`rx` gaps.** `(rx (category latin))` errors where Emacs yields `"\\cl"`;
  `(rx (in ?a ?b "0-9"))` yields `"[ab0-9]"` against Emacs's `"[0-9ab]"`;
  `(rx (or))` yields `"\\(?:\\)"` against Emacs's ``"\\`a\\`"``; and
  `minimal-match`/`maximal-match` are ignored (`(rx (minimal-match (one-or-more
  "a")))` → `"a+"`, not `"a+?"`).
- **`cl-defgeneric` answers its own name** where Emacs answers `nil`, and the
  `(head SYMBOL)` specializer is unsupported.
- **`string-pixel-width`** is void.

## Round 22 — a string is a mutable object, and a closure keeps only what it uses

Reference: **GNU Emacs 31.1** (`/opt/homebrew/bin/emacs`). Earlier rounds quote
30.2; that binary is no longer installed on this machine, so every measurement
below states what was actually run. Where a form is also recorded in an earlier
round the two readings agree — R21's `(let ((n 1) (m 2)) (format "%S" (lambda
() n)))` reading `"#[nil (n) ((n . 1))]"` reproduces byte for byte on 31.1 —
so the rules exercised here did not move between the two releases. Two forms
that DO differ between the releases are named in "Still open" rather than
asserted anywhere.

Forms were run through a two-process driver (one `emacs -Q --batch -l` and one
`elisp` over the same generated file, `(princ (format "%S" FORM))` per line,
with a `lexical-binding: t` cookie), so a whole probe set is one process per
engine and the corpus state cannot leak between forms in one engine but not the
other.

### R22-A. Strings were immutable — ✅ FIXED

`aset` on a string signalled `arrayp`; `store-substring` and `clear-string`
were void; `fillarray` refused anything but a vector.

```text
                                                          emacs 31.1  elisprs (before)
(let ((s (copy-sequence "ab"))) (aset s 0 ?z) s)          "zb"        (wrong-type-argument arrayp "ab")
(let* ((a (copy-sequence "ab")) (b a)) (aset a 0 ?z) b)   "zb"        (wrong-type-argument arrayp "ab")
(progn (defun f () "ab") (aset (f) 0 ?z) (f))             "zb"        (wrong-type-argument arrayp "ab")
(aset "ab" 0 ?z)                                          122         (wrong-type-argument arrayp "ab")
(let ((s (copy-sequence "abcdef"))) (store-substring s 1 "XY") s)
                                                          "aXYdef"    (void-function store-substring)
(let ((s (copy-sequence "abc"))) (clear-string s) (append s nil))
                                                          (0 0 0)     (void-function clear-string)
(let ((s (copy-sequence "ab"))) (fillarray s ?z) s)       "zz"        (wrong-type-argument arrayp "ab")
```

R21 named the trap and it is real: `Value::Str` is an `Arc<String>` *value*, and
the only way to write through a shared `Arc` is `Arc::make_mut`, which copies
whenever the buffer is shared. The write would land on a private copy — the
alias line above would answer `"ab"` — and the copy would break the pointer
identity R21-A had just established for `eq`.

What actually holds both properties is the same thing that already holds them
for a cons: **a string is an arena object.** `Obj::Str(Arc<String>)` is the
cell, the arena handle is the identity `eq` compares, and a write installs a
fresh `Arc` in the cell so every reference sees the new text. `Value::Str`
survives only as a *transient* — the form a builtin builds a result in before
`ElispHost::promote_string` promotes it at the subr-return boundary
(`host.rs`), and the form `ElispHost::str_view` hands back for reading.

Four details that had to be got right, each of which is a silent wrong answer
rather than an error if missed:

- **The empty string is one shared object.** `(eq "" (make-string 0 ?a))` is
  `t`, so `new_string_arc` answers the single `ElispHost::empty_string` cell for
  any zero-length text. It is allocated in the built-in arena prefix, so its
  handle is the same on the cache-hit and cache-miss paths.
- **Text properties travel with the write.** `string_props` is keyed by the text
  allocation and a write installs a fresh one, so `set_string_text` re-keys the
  entry: `(let ((s (propertize "abc" 'p 1))) (aset s 0 ?z) s)` is
  `#("zbc" 0 3 (p 1))`, not `"zbc"`.
- **A hash table does NOT rehash.** Emacs hashes at `puthash` time, so mutating
  a key strands the entry:
  `(let ((h (make-hash-table :test 'equal)) (s (copy-sequence "abc")))
  (puthash s 1 h) (aset s 0 ?z) (gethash "zbc" h))` is `nil` in both.
- **`Faset` checks the index BEFORE the character.** `(aset s 5 'x)` is
  `(args-out-of-range "ab" 5)`, not `(wrong-type-argument characterp x)`.
  `Fstore_substring` goes further and checks *per character*, so a too-long OBJ
  writes what fits and the error names the partially-written string:
  `(let ((s (copy-sequence "abc"))) (store-substring s 1 "XYZW"))` is
  `(args-out-of-range "aXY" 3)`.

A string literal is a cell the *reader* allocates (`reader.rs`), which is why
`(progn (defun f () "ab") (aset (f) 0 ?z) (f))` answers `"zb"`: Emacs 30 removed
pure space, so the string a function returns is one object, not a fresh copy per
call. That moved every string constant in a compiled chunk from an inline
`Value::Str` to a `Value::Obj` handle, so `cache::SHARD_FORMAT_VERSION` went to
10 — a v9 shard replays literals that are not string objects at all, which would
print correctly and then signal `arrayp` on the first write.

`tests/parity_mutable_strings.rs` (7 tests, 40 forms).

### R22-B. An interpreted closure captured its whole enclosing scope — ✅ FIXED

```text
                                                          emacs 31.1              elisprs (before)
(let ((n 1) (m 2)) (format "%S" (lambda () n)))           "#[nil (n) ((n . 1))]"  "#[nil (n) ((m . 2) (n . 1))]"
(let ((n 1)) (format "%S" (lambda () 5)))                 "#[nil (5) (t)]"        "#[nil (5) ((n . 1))]"
(let ((n 1)) (format "%S" (lambda (n) n)))                "#[(n) (n) (t)]"        "#[(n) (n) ((n . 1))]"
(let ((n 1)) (format "%S" (lambda () (let ((n 2)) n))))   "#[nil ((let ((n 2)) n)) (t)]"
                                                                                  "#[nil ((let ((n 2)) n)) ((n . 1))]"
(let ((n 1)) (format "%S" (lambda () 'n)))                "#[nil ('n) (t)]"       "#[nil ('n) ((n . 1))]"
```

Emacs prunes in `cconv-make-interpreted-closure` (`lisp/emacs-lisp/cconv.el`),
whose own comment gives the reason: "reduce ENV to the part actually used by the
function, so we are closer to the ideal of 'safe for space'. In practice it has
two benefits: it makes closures a bit more predictable and human-readable, and
more importantly it avoids accidentally including values that we cannot print
`read'ably." The analysis is `cconv-fv` / `cconv-analyze-form`; the port is
`src/freevars.rs`, applied by `ElispHost::trim_lex` from
`instantiate_closure` (`host.rs`).

Three rules are load-bearing, and each was measured rather than assumed:

- **Environment order, not mention order.**
  `(let ((a 1) (b 2) (c 3)) (lambda () (list c a)))` and the same body written
  `(list a c)` both close over `((c . 3) (a . 1))` — Emacs reads the survivors
  out of the environment with `assq`, so the environment's order wins.
- **Only the innermost binding of a shadowed name survives**, for the same
  reason: `assq` stops at the first match.
- **The kept bindings SHARE their value cells with the enclosing chain.** Emacs
  prunes with `(mapcar (lambda (fv) (assq fv env)) …)`, which hands back the very
  cons cells, so `setq` still crosses the closure boundary:
  `(let ((n 1) (m 2)) (let ((f (lambda () (setq n (1+ n))))) (funcall f) n))` is
  `2`. `Scope`'s value is therefore an `Rc<RefCell<Value>>` rather than an owned
  `RefCell<Value>`; an owned cell per node would have given the closure a private
  copy and answered `1`.

What counts as a reference is syntactic, exactly as in cconv: `setq`'s target
does, a nested `lambda`'s free variables do, a reference inside a branch that
can never run does (`oclosure--lambda` depends on that — it emits a dead
`(if t nil SLOT…)` so an unread slot stays in the captured environment for the
accessors), and `'n`, `#'n` and a call head `(n)` do not.

The free-variable set is computed once per closure TEMPLATE and memoized on the
host (`ElispHost::closure_free`): a `lambda` inside a loop instantiates a fresh
closure per iteration off one template, and re-walking its source every time
would put an O(body) cost on every evaluation of the `lambda` form. It is derived
from the template's source, so it is never serialized — a cache hit recomputes it
on the first instantiation.

`tests/parity_closure_capture_pruning.rs` (7 tests, 24 forms).

### R22-C. `macroexpand-all` did not expand `lambda` — ✅ FIXED

`lambda` is a macro in Emacs (`subr.el`: `(list 'function (cons 'lambda cdr))`),
so expansion wraps it — and `cconv-make-interpreted-closure` stores the
*expanded* body, which makes the wrapper visible in a printed closure:

```text
                                                    emacs 31.1                elisprs (before)
(macroexpand-all '(list (lambda () n)))             (list #'(lambda nil n))   (list (lambda nil n))
(macroexpand-all '(lambda () n))                    #'(lambda nil n)          (lambda nil n)
(let ((n 1) (m 2)) (format "%S" (lambda () (lambda () m))))
                                                    "#[nil (#'(lambda nil m)) ((m . 2))]"
                                                                              "#[nil ((lambda nil m)) ((m . 2) (n . 1))]"
```

The same arm also stopped `#'(lambda …)` from being treated as quoted data: its
body is code, and Emacs's `macroexp--expand-all` expands it. Quoted data is
still never touched — `(macroexpand-all ''(lambda () n))` is `'(lambda nil n)`
in both.

### R22-D. `call_function`'s frame carried the FFI fallback — ✅ FIXED

Not a parity bug; a stack-depth one, found because
`tests/eval.rs::emacs_parity_local_functions_and_let_alist` began overflowing a
test thread's 2 MiB stack. `call_function` is on the elisp recursion path — every
nested elisp call stacks one of its frames — and it is already a large function.
A local declared in one of its cold branches is a stack slot in *every* frame
whether the branch runs or not, so the inline-Rust FFI fallback's argument vector
widened the whole recursion. It is now `#[inline(never)] fn try_rust_ffi`, a call
away from the frame. Measured: the test overflows at `RUST_MIN_STACK=2097152`
before the split and passes after it.

### R22-E. `--tiers`: elisprs reaches no native code, and loop shape is not why

```text
$ elisp --tiers loop.el            # (while (< i 200000) (setq s (+ s i)) (setq i (1+ i)))
ops                     32
block-JIT eligible      false
block-JIT compiled      false
largest eligible region 0..4 (4 ops)
loop @5                trace-eligible=false traced=false blacklisted=false
block-ineligible ops
  Extended              8
  ExtendedWide          2
  LoadUndef             1
reaches native code     false
```

The loop shape is NOT the gate here. groovyrs's fix was for a loop that did not
end in a backward branch to its own anchor; elisprs's `while` already lowers to
one — the disassembly ends the body with `Jump(5)` onto the header at 5, which
is exactly what fusevm's `is_trace_eligible` accepts (`Op::Jump(t) |
Op::JumpIfTrue(t) | Op::JumpIfFalse(t) if *t == anchor_ip`, `jit.rs`). Rotating
the lowering would change nothing.

The gate is the op *kind*. `is_trace_op_allowed_at` (`jit.rs`) falls through to
`is_block_eligible_op_at` for anything it does not name, and `Op::Extended` is
not eligible for either tier. Every elisp variable read and write is an
`Op::Extended` host callback — `Extended(2, 0)` is `GETVAR`, `Extended(3, 0)` is
`SETVAR`, `Extended(0, 0)` is `TRUTHY` — because an elisp variable lives in the
`ElispHost` (a symbol value cell, or a `Scope` node in the lexical chain), not in
a fusevm slot or global. `dolist` and `dotimes` expand to `let` + `while`, so
they lower to the same ops and report the same gating reason.

Reaching native code would mean lowering lexical variables to fusevm SLOTS
(`Op::GetSlot`/`Op::SetSlot`, which both tiers accept) instead of host GETVAR /
SETVAR — a lexical-slot allocator in the compiler, not a loop rotation. That is
a real change with a real payoff and it is not in this round.

### Still open

- **`eq` on floats.** `(let ((f 1.5)) (eq f f))` is `t` in Emacs and `nil` here;
  so is `(let ((l (list 1.5))) (eq (car l) (car l)))`. Two separately-read equal
  floats are `nil` in both, and `eql`/`equal` on floats are already right — so
  the only gap is one object read twice. Boxing floats the way strings were just
  boxed would close it, and the cost is not the same trade: a string is read
  through `str_text` at a bounded number of sites, whereas a float is the payload
  of every arithmetic op in the VM, `Op::Add`/`Op::Mul`/`Op::NumLt` included.
  Making `Value::Float` an arena handle would put an arena probe on the numeric
  hot path and would end the fusevm-native lowering of `+`/`-`/`*`/comparisons
  (`compiler.rs` emits `Op::Add`, `Op::Mul`, `Op::NumLt` &c. directly), which is
  the only part of elisp that reaches fusevm's own opcodes at all — see R22-E for
  how little else does. Measured shape of the trade rather than an assertion that
  it is not worth it: the fix is one representation change, the cost is every
  float arithmetic op in the language, and the observable difference is a single
  `eq` answer that `eql` already gives correctly.
- **No unibyte/multibyte string distinction.** `multibyte-string-p` is
  approximated in the prelude as "has a non-ASCII character", and a string holds
  Rust `String` text with no unibyte flag, so the character-width edges of `aset`
  diverge: `(let ((s (copy-sequence "ab"))) (aset s 0 233) s)` is `"\351b"` in
  Emacs (a raw byte in a unibyte string) and `"\u{e9}b"` here. The two forms whose
  answers also differ between Emacs 30 and 31 are in this family and are asserted
  nowhere: `(aset UNIBYTE 0 955)` and `(aset MULTIBYTE 0 955)`. Closing it means a
  unibyte/multibyte flag on `Obj::Str` and a byte-vs-character text model, not a
  patch to `aset`.
- **`define-hash-table-test`** is still void, and `make-hash-table :test MY=`
  falls back to `eql`. The obstacle named in R21 is the right one and it is
  re-entrancy, not the API: `hash_eq`/`hash_key` run while the host is borrowed
  (`with_host`), and a user test has to call back into elisp, which needs the
  borrow released. The shape that would work is the one the `eval`/`load`/`sort`
  intrinsics already use — resolve the test function OUT of the borrow, then run
  the comparison outside it — which means hash lookup can no longer hold a
  `&mut ElispHost` across the probe. That is a change to the hash table's calling
  convention, not a missing builtin.
- **Generators.** `iter-defun`, `iter-lambda`, `iter-next`, `iter-do` and
  `iter-end-of-sequence` are all void; the CPS transform `generator.el` performs
  has no counterpart here.
- **`rx` gaps.** `(rx (category latin))` errors where Emacs yields `"\\cl"`;
  `(rx (in ?a ?b "0-9"))` yields `"[ab0-9]"` against Emacs's `"[0-9ab]"`;
  `(rx (or))` yields `"\\(?:\\)"` against Emacs's ``"\\`a\\`"``; and
  `minimal-match`/`maximal-match` are ignored.
- **`pcase-lambda`, the explicit `` (\` PAT) `` spelling and compound `cl-type`
  specifiers** are missing.
- **`cl-defgeneric` answers its own name** where Emacs answers `nil`, and the
  `(head SYMBOL)` specializer is unsupported.
- **`string-pixel-width`** is void.

## Round 23 — the `rx` translator, a user-defined hash test, and the float decision

Reference: **GNU Emacs 31.1** (`/opt/homebrew/bin/emacs`), the installed
binary; see round 22's header for why it is not 30.2 and for the cross-check
that the rules exercised here did not move between the two. Every form below
was run through the same two-process driver (one `emacs -Q --batch -l` and one
`elisp` over the same generated file, one `(princ (format "%S" FORM))` per
line, with a `lexical-binding: t` cookie and `(require 'cl-lib)` /
`(require 'generator)` where the form needs them).

### R23-A. `rx`'s character alternatives were concatenation — ✅ FIXED

The four gaps round 21 listed were one gap and three neighbours of it.
`rx--charset` concatenated its arguments in the order given, which is only
accidentally right: Emacs sorts the characters, merges adjacent ones into
ranges, moves `]` to the front and `^`/`-` to the back, and drops the brackets
entirely for a single character.

```text
                          emacs 31.1      elisprs (before)
(rx (in ?a ?b "0-9"))     "[0-9ab]"       "[ab0-9]"
(rx (in "abc"))           "[a-c]"         "[abc]"
(rx (any ?a))             "a"             "[a]"
(rx (any "]"))            "]"             "[]]"
(rx (any "^"))            "\^"            "[^]"
(rx (any "^-a"))          "[_-a^]"        "[^-a]"
(rx (any "--/"))          "[./-]"         "[--/]"
(rx (any alpha ?z))       "[z[:alpha:]]"  "[[:alpha:]z]"
(rx (any))                "\`a\`"         "[]"
(rx (not (any "\n")))     "."             "[^\n]"
```

`rx--string-to-intervals`, `rx--condense-intervals`, `rx--parse-any` and
`rx--generate-alt` are ported from rx.el and now back `any`/`in`/`char` and
`not`. One piece is deliberately not ported and is named in the code rather
than silently dropped: rx.el also re-expresses an interval set covering the
raw-byte boundary `#x3fff7f` in complemented form, and elisprs has no raw-byte
model, so nothing the reader can build reaches that case.

The other three:

- `(rx (category latin))` errored. `rx--categories` is ported, so it is `"\cl"`
  and `(rx (not (category latin)))` is `"\Cl"`. `not` also learned
  `(syntax X)`, `(not (not X))` and the character-class symbols, which were an
  error or bracket-string surgery before.
- `(rx (or))` answered `"\(?:\)"` where Emacs answers the never-matching
  `regexp-unmatchable`, and `(rx (or "a"))` bracketed a single branch.
- `minimal-match`/`maximal-match` were ignored. They set the greediness of
  every quantifier in their body (`rx--control-greedy`), so
  `(rx (minimal-match (one-or-more "a") (zero-or-more "b")))` is `"a+?b*?"`.
  Only the LONG spellings consult it — rx.el's dispatch gives `*`/`+`/`?` their
  own greediness and `*?`/`+?`/`??` their own — which is why
  `(rx (minimal-match (+ "a")))` stays `"a+"` while
  `(rx (minimal-match (opt "a")))` is `"a??"`. `*?` and `+?` were missing.

66 probe forms across five sets, 0 divergences.

### R23-B. The elisp call path could not reach `max-lisp-eval-depth` — ✅ FIXED

Not a parity bug against a form; a structural one, found because a test began
overflowing a test thread's 2 MiB stack after the round's prelude grew.

One nested elisp call is several Rust frames deep — `run_closure`, the nested
`VM::run`, its dispatch loop, `ext_dispatch`, `call_function` — and elisp
recursion is bounded by `max-lisp-eval-depth` (1600), not by the OS stack. On a
thread with the platform default stack that limit is unreachable: the process
aborts on a hardware stack overflow first, which is not a signal any
`condition-case` can catch. `run_closure` now grows the stack on demand
(`stacker::maybe_grow`), which the reader already did for the same reason
(`reader.rs`'s `read_form`). `excessive-lisp-nesting` is now what fires, on any
thread — verified for both the default limit and `(let ((max-lisp-eval-depth
200)) …)`.

### R23-C. `(head X)`, `cl-defgeneric`'s value, `string-pixel-width` — ✅ FIXED

```text
                                                    emacs 31.1  elisprs (before)
(cl-defmethod g ((x (head foo))) …) then (g '(foo 1))  headfoo  (void-variable foo)
(cl-defgeneric gz (x))                                 nil      gz
(string-pixel-width "ab\tc")                           9        (void-function …)
```

`(head SYMBOL)` is not an evaluated specializer — it names the symbol the
argument's car must be `eq` to — but `cl--method-spec` built a form that
evaluated it. Where the name happened to be bound it dispatched on THAT value
instead, so `(let ((foo 'bar)) … (g '(foo 1)))` is `hf` in Emacs and was
`cl-no-applicable-method` here. `(eql EXPR)` keeps evaluating EXPR, which
Emacs 30 allows.

`string-pixel-width` is not `string-width`: in batch a character is one pixel
per display column, so the pixel width is the column ADVANCE, and a TAB
advances to the next multiple of `tab-width` rather than counting a flat
`tab-width` columns — `(string-pixel-width "ab\tc")` is 9 where
`(string-width "ab\tc")` is 11. `window-text-pixel-size` reports the widest
line, so `(string-pixel-width "a\nb")` is 1. `tab-width` itself was void and is
now a global defaulting to 8 (buffer-local in Emacs; elisprs has no per-buffer
display model).

### R23-D. `pcase-lambda` and a compound `cl-type` — ✅ FIXED

```text
                                                        emacs 31.1  elisprs (before)
(funcall (pcase-lambda (`(,a ,b)) (+ a b)) '(1 2))      3           (invalid-function (cons a (cons b nil)))
(pcase 3 ((cl-type (integer 0 5)) 'in) (_ 'out))        in          (wrong-type-argument symbolp (integer 0 5))
```

Emacs's `pcase-lambda` tests each parameter for a `` \` `` head, because there
a backquote pattern survives macroexpansion as a `` (\` PAT) `` form. This
reader expands backquote EAGERLY, so `` `(,a ,b) `` arrives already as the
`(cons a (cons b nil))` pattern — which is exactly the structural pattern
`pcase--compile` takes. The test here is therefore "is the parameter a cons":
a symbol (`&optional`/`&rest` included) is an ordinary parameter, anything else
is a pattern that a `pcase-let*` destructures around the body. The error above
is the same fact seen from the other side — the pattern was being used as the
parameter LIST.

`pcase`'s `cl-type` named a predicate by mangling the type's symbol name, which
a compound specifier has none of. It routes through `cl-typep` now, which
already handled compound types — what `cl-typecase` had been doing all along.

### R23-E. `define-hash-table-test` — ✅ FIXED, and the obstacle was the borrow

```text
(define-hash-table-test 'ci (lambda (a b) (string= (downcase a) (downcase b)))
                            (lambda (a) (sxhash-equal (downcase a))))
(let ((h (make-hash-table :test 'ci)))
  (puthash "Foo" 1 h) (list (gethash "foo" h) (gethash "FOO" h)))
  emacs 31.1   (1 1)
  elisprs      (nil nil)          ; :test MY= silently fell back to eql
```

Round 21 named the obstacle correctly and it is not the missing builtin.
TESTFN and HASHFN are elisp, so a lookup on such a table has to CALL elisp —
and `hash_eq`/`hash_key` ran inside the `&mut ElispHost` that a subr body
holds, where a nested call cannot happen.

The shape that solves it already existed in the tree: `mapcar`, `sort`,
`maphash` and `mapatoms` are registered with `defsubr` — so `subrp` and
`#'NAME` stay right — but carry an `intercepted_subr` body, and
`host::call_function` matches them by name and runs them OUTSIDE the borrow.
`gethash`/`puthash`/`remhash`/`make-hash-table` join them. A built-in test
still runs the whole operation in ONE borrow, because the intercept delegates
straight to the old body; only a user test re-enters, and it takes the host in
short bursts — read the candidate slots out, drop the borrow, run TESTFN.
`make-hash-table` is intercepted for the same reason: the declaration lives on
the symbol's `hash-table-test` property, an elisp plist, so resolving
`:test NAME` reads elisp.

Four details were measured rather than assumed:

- Emacs hashes the value HASHFN *returns* with the ordinary `equal` hash
  (`hashfn_user_defined`, fns.c), so two keys HASHFN maps to `equal` values
  share a bucket and TESTFN decides.
- A `puthash` onto a key the test already matches keeps the ORIGINAL key object
  and replaces only the value: after `(puthash "Foo" 1 h)` and
  `(puthash "FOO" 2 h)` the count is 1 and `maphash` still reports `"Foo"`.
- `hash-table-test` answers the declared NAME, not one of the three built-in
  test symbols.
- An undeclared name is `(error "Invalid hash table test" NAME)`, not a silent
  `eql`.

The table carries its own `(NAME TESTFN HASHFN)`, which the heap image now
serializes: a v10 shard would replay such a table with NO user test, silently
answering `eql` and missing every key it used to find, so
`cache::SHARD_FORMAT_VERSION` is 11.

### R23-F. `eq` on floats — NOT FIXED, and here is the measurement

The gap is real and wider than the one form round 21 recorded — it is every
identity primitive, exactly as it was for strings before round 22:

```text
                                            emacs 31.1   elisprs
(let ((f 1.5)) (eq f f))                    t            nil
(let ((l (list 1.5))) (eq (car l) (car l))) t            nil
(let ((f 1.5)) (memq f (list f)))           (1.5)        nil
(let ((f 1.5)) (assq f (list (cons f 1))))  (1.5 . 1)    nil
(let ((v (make-vector 1 1.5))) (eq (aref v 0) (aref v 0)))  t   nil
(progn (defun g () 1.5) (eq (g) (g)))       t            nil
(let ((f 1.5) (g 1.5)) (eq f g))            nil          nil    ; already right
(let ((f 1.5)) (eql f f))                   t            t      ; already right
```

Round 22 fixed the same class for strings by making them arena objects, so the
obvious move is to do it again. The measurement says the trade is not the same
one, for two reasons.

**Cost 1 — it ends the native lowering of arithmetic.** The compiler emits
fusevm's own `Op::Add`/`Op::Sub`/`Op::Mul`/`Op::NumLt` for two-argument
arithmetic; with boxed floats both operands would be `Value::Obj` handles and
every one of them would become a host subr call. That difference is directly
measurable today, because a THREE-argument `+` already takes the host path
(`(+ s 1.5)` lowers to `Op::Add`, `(+ s 1.5 0.0)` to `Extended(1, 3)` — the
`--disasm` output shows both). Over an empty 300 000-iteration `while` loop,
best of three runs, debug build:

```text
empty loop                       0.99 s
+ one native float add           1.14 s   -> +0.15 s, 0.50 us per add
+ one hosted float add           1.49 s   -> +0.50 s, 1.67 us per add
+ one allocating host call       1.56 s   -> +0.57 s, 1.90 us per call
```

So a float arithmetic operation costs **3.3x** more off the native op than on
it (the same pair measured 2.7x on an earlier run; the direction is stable, the
exact factor is not). Boxing forces every float operation onto the slower side
AND adds the allocation, which is the third line.

**Cost 2 — the arena has no collector.** `ElispHost::alloc` pushes onto
`arena: Vec<Obj>` and nothing ever removes an entry: there is no
`garbage_collect`, no sweep, no `arena.truncate` anywhere in the tree. Every
elisp heap type already pays this — a 400 000-iteration loop that conses once
per iteration peaks at 772 MB against 235 MB for the same loop allocating
nothing — and round 22 signed strings up for it too (the same loop binding a
fresh string per iteration peaks at 754 MB, where an `Arc<String>` was freed at
its last reference). That was worth it: a string is an aggregate a program
holds a bounded number of, and the identity is what `aset` needs to be visible
at all. A float is the payload of every arithmetic step, so boxing would retain
one cell per arithmetic RESULT, and a numeric loop would grow the arena without
bound. That is not a slowdown, it is a leak proportional to the loop count.

**What the gap actually costs.** `eql` and `equal` on floats are already
correct, and `eql` is what `memql`, `cl-member`, `pcase`'s literal patterns and
an `eql`-test hash table all use — so the only reachable difference is a
program that puts a float through an `eq`-keyed structure and expects to find
it, which in Emacs's own tree is what `eql` is for.

**Decision: not boxed.** Revisit if elisprs grows a collector, which removes
cost 2 and is the precondition that makes cost 1 the only question.

### R23-G. `--tiers`: which gate applies, and it is not loop shape

```text
$ elisp --tiers loop.el            # (while (< i 200000) (setq s (+ s i)) (setq i (1+ i)))
ops                     32
block-JIT eligible      false
block-JIT compiled      false
largest eligible region 0..4 (4 ops)
loop @5                trace-eligible=false traced=false blacklisted=false
block-ineligible ops
  Extended              8
  ExtendedWide          2
  LoadUndef             1
reaches native code     false
```

`dolist` and `dotimes` expand to `let` + `while`, lower to the same op mix, and
report the same thing (`Extended` 11 / 10, `ExtendedWide` 6, one `LoadUndef`,
`trace-eligible=false`). Three candidate explanations, checked against the
disassembly rather than assumed:

1. **`Op::CallBuiltin` (`jit.rs:6670`) — does not apply.** elisprs emits no
   `Op::CallBuiltin` at all; `grep -c CallBuiltin src/compiler.rs src/host.rs`
   is 0 in both. An elisp function call is `Op::Extended(CALL, argc)`.
2. **Loop shape — does not apply either.** elisprs's `while` already ends its
   body with a backward branch onto its own header (`Jump(5)` onto op 5, and
   `Jump(6)`/`Jump(8)` for `dolist`/`dotimes`), which is exactly what
   `is_trace_eligible` accepts (`Op::Jump(t) | Op::JumpIfTrue(t) |
   Op::JumpIfFalse(t) if *t == anchor_ip`, `jit.rs:7013`). Rotating the
   lowering, which is what fixed a sibling frontend, would change nothing here.
   The stack-imbalance variant does not apply either: a statement-position `if`
   with no else lowers to `JumpIfFalse` / then-branch / `Jump` / `LoadUndef` /
   `Pop`, so both paths leave exactly one value for one `Pop`.
3. **The op KIND is the gate.** `is_block_eligible_op_at` opens with
   `if let Op::Extended(id, _) = op { return global_extension_for(*id).is_some() }`
   (`jit.rs:4546`), and `is_trace_op_allowed_at` falls through to it for
   anything it does not name (`jit.rs:6684`). fusevm has a documented seam for
   a frontend to lower its own extended ops to Cranelift IR — implement
   `JitExtension::emit_extended`, register it with `register_global_extension`,
   and reach the host through `ExtJitCtx::call_host` — and **elisprs registers
   none** (`grep -c register_global_extension src/` is 0). So every
   `Op::Extended` is refused by both tiers, and there are 8–11 of them in each
   loop body: `Extended(2, 0)` is GETVAR, `Extended(3, 0)` SETVAR,
   `Extended(0, 0)` TRUTHY, `Extended(1, N)` CALL, `ExtendedWide(6/7, N)`
   LETBIND/UNBIND. Every elisp variable read and write is one, because an elisp
   variable lives in the `ElispHost` — a symbol value cell, or a `Scope` node in
   the lexical chain — not in a fusevm slot or global.

`LoadUndef` is listed too, and it is a real second gate: the tool asks fusevm
per op (a one-op chunk through `is_block_eligible`), and fusevm refuses it. In
a plain `while`, in `dolist` and in `dotimes` the `LoadUndef` sits AFTER the
loop, outside the traced body; a statement-position `if` with no else puts one
INSIDE it, so that shape would still be refused even with the `Extended` gate
gone.

The reporter itself is honest about which thread it measures: `main` wraps
everything, `--tiers` included, in `with_interpreter_stack`, so the run and the
inspection happen on the same `elisprs-interp` thread and fusevm's caches are
the ones the run just filled.

Reaching native code therefore means one of two things, neither of them a loop
rotation: implement `JitExtension` for elisprs's extended ops, or lower lexical
variables to fusevm SLOTS (`Op::GetSlot`/`Op::SetSlot`, which both tiers
accept) instead of host GETVAR/SETVAR — a lexical-slot allocator in the
compiler. Both are real work with a real payoff and neither is in this round.

### Still open

- **Generators.** `iter-defun`, `iter-lambda`, `iter-next`, `iter-do` and
  `iter-end-of-sequence` are still void. The semantics were measured and are
  recorded here so the next attempt starts from them: `(iter-next IT)` answers
  the yielded values in order; exhaustion signals `iter-end-of-sequence` with
  the body's RETURN value as data (`(iter-defun f () (iter-yield 1) 99)` ends
  with `99`, a body ending in nil with `nil`); `(iter-next IT VALUE)` makes
  VALUE the value of the suspended `iter-yield`, so
  `(iter-defun f () (iter-yield (+ 1 (iter-yield 0))))` answers `0` then `11`
  for `(iter-next it 10)`; an empty body signals immediately.
  What it needs is not a builtin but `generator.el`'s CPS transform, and the
  size is worth stating rather than guessing at: the file is 802 lines, of
  which `cps--transform-1` is a ~270-line `pcase` over every special form
  (lines 199–470), plus `cps--make-catch-wrapper`,
  `cps--make-condition-wrapper`, `cps--make-unwind-wrapper` and the
  `cl-loop` integration. A PARTIAL transform is the wrong answer here: a
  special form it does not handle does not error, it silently produces a
  generator that resumes in the wrong place.
- **`(or CHAR CHAR)` does not sort.** `(rx (or ?b ?a))` is `"[ab]"` in Emacs
  and `"[ba]"` here. Not one of the four gaps and not the charset machinery
  either: Emacs routes an all-strings `or` through `regexp-opt`, whose
  rendering is deliberately NOT the `any` one — `(rx (or "a" "b" "c"))` is
  `"[abc]"` where `(rx (in "abc"))` is `"[a-c]"`, so it sorts but does not
  condense into ranges. Closing it means porting `regexp-opt`, not reusing
  `rx--generate-alt`.
- **`eq` on floats** — see R23-F. Decided, not deferred: the measurement is
  above and the precondition for revisiting it is a collector.
- **No unibyte/multibyte string distinction** — unchanged from round 22.
- **The arena has no collector.** Named here because R23-F turns on it and
  because round 22 enlarged its reach: `alloc` only ever pushes, so every
  string, cons, vector and hash table a program allocates is retained for the
  process lifetime. Measured above (772 MB for 400 000 conses against 235 MB
  for the same loop allocating nothing). Pre-existing for every other heap
  type; new for strings as of round 22, which is the price of the identity
  `aset` needs.

## Round 24 — sweeping the surfaces the parity files had not reached

Reference: **GNU Emacs 31.1** (`/opt/homebrew/bin/emacs`); see round 22's
header. Round 23 closed the items earlier rounds had listed, so this one went
looking instead: the 43 `parity_*.rs` files were enumerated first, and the
sweep aimed at what they do NOT cover. Six probe sets, 250 forms:

```text
file-name functions                        54 forms   1 divergence
buffers / narrowing / markers              30 forms   1
errors / loops / setf places / printer     40 forms   2
obarrays / char-tables / sort / plists     40 forms   0
map.el / subr-x threading / seq.el         46 forms   1
regexp / replacement / key sequences       40 forms   4
```

Two of those readings were WRONG on the first pass and are worth recording as
method rather than as findings. `(progn (string-match "z" "abc") (match-data))`
looked like a divergence and is not: a failed match leaves the previous match
data alone, so the answer depends on whatever ran earlier IN THE SAME PROCESS,
and the two engines had run different earlier forms — `regexp-opt` itself calls
`string-match`. Re-run in isolation, every match-data form agrees. Separately, a
whole probe set reported as divergent because Emacs needs `(require 'map)` and
elisprs preloads it; the driver now requires the libraries on the Emacs side.

### R24-A. Compiler macros were never applied — ✅ FIXED

A function may declare a rewrite for its own call sites. Emacs applies it in
`macroexp--expand-all`, which is why the same form answers differently through
`load` and through plain `eval`:

```text
(eval '(let ((l nil)) (add-to-list 'l 1) l) t)          ; (void-variable l)
(macroexpand-all '(let ((l nil)) (add-to-list 'l 1) l))
  => (let ((l nil)) (if (member 1 l) l (setq l (cons 1 l))) l)
```

elisprs had the storage (`function-put 'compiler-macro`) and the `declare`
bridge, but nothing consulted them, so `add-to-list` on a lexical variable was
`(void-variable l)` on both paths. `macroexpand_all` applies them now and the
`eval` builtin deliberately does not — that difference is the mechanism, not an
accident of it.

The lookup lives in an elisp plist, so asking would cost an elisp call on every
call form in every file. `ElispHost::compiler_macros` is the pre-filter: the one
place the property is written records the symbol handle, and the elisp lookup
runs only for a head that really has one. A handler that errors, or that answers
its own argument, leaves the form alone, as `macroexp--compiler-macro` does.

`add-to-list` gets subr.el's handler, registered by hand rather than through
`declare`: this prelude is ONE file and the bridge is defined far below
`add-to-list`, so a `declare` there is silently dropped. Its body is the
faithful one too — `member` / `memq` / `memql` / a hand walk, chosen by
COMPARE-FN — which is observable through a COMPARE-FN with side effects and
through how many times it is called.

### R24-B. `expand-file-name` did not always answer an absolute name — ✅ FIXED

```text
                                        emacs 31.1                elisprs (before)
(expand-file-name "b" "a")              "<default-directory>/a/b"  "a/b"
(expand-file-name "x" "")               "<default-directory>/x"    "x"
(expand-file-name "a" "~")              "/h/a"                     "~/a"
(expand-file-name "" "/a")              "/a"                       "/a/"
```

DIR is itself expanded when it is relative, empty or `~`-prefixed. Separately
the trailing slash was read off the JOINED path rather than off NAME — DIR
always has one — while `(expand-file-name "b/" "/a")` still keeps it. The one
degenerate call Emacs's C leaves alone, `("" "")` answering `""`, is
implemented as the special case it is rather than left divergent.

### R24-C. `narrow-to-region` clamped where Emacs signals — ✅ FIXED

`(narrow-to-region 0 3)` silently narrowed from 1; it is
`(args-out-of-range 0 3)`, naming the arguments in the order GIVEN rather than
the swapped order. An inverted but in-range pair is still accepted and swapped,
and the check is against the BUFFER rather than the current restriction —
narrowing wider than the current restriction is legal and must not signal.

### R24-D. Three void functions — ✅ FIXED

`text-property-any` and `text-property-not-all` (textprop.c). The range check
is separate from the walk on purpose: the datum names START and END as given,
so letting `get-text-property` report the first bad position it reached would
answer `(args-out-of-range 8 8)` where Emacs answers `(args-out-of-range 0 9)`.

`listify-key-sequence` (subr.el). A UNIBYTE string encodes the meta bit as the
high bit, so a character above 127 converts back to the meta modifier, while a
vector or a MULTIBYTE string holds real events and is taken as-is — which is
why `(listify-key-sequence (string 200 201))` is `(200 201)` and not two meta
characters.

`looking-back` (subr.el) — `looking-at` for the text before point. Writing it
is what exposed R24-F.

### R24-E. `let-alist` did not descend, and `.foo` printed escaped — ✅ FIXED

`(let-alist '((a . 1) (b . ((c . 2)))) .b.c)` answered nil: the macro bound the
whole `.b.c` name as one key. A dotted chain descends, which is also why an
intermediate that is not a list signals `listp` rather than answering nil.
Ported from let-alist.el including the escape hatch — a SECOND leading dot
means the ordinary symbol, so `..a` is the lexical variable `.a` — and the
expansion now matches Emacs's byte for byte, gensym included.

Underneath it was a printer bug: `(prin1-to-string (intern ".foo"))` was
`"\.foo"` where Emacs prints `".foo"`. A leading dot needs an escape only when
the name would otherwise read as something else — `.` is the dotted-pair
separator, `.5` is a number — so the condition is "the whole name is dots".
Verified three ways: `--eval`, a loaded file, and a read round-trip.
`tests/eval.rs::emacs_parity_symbol_read_print_escapes` had asserted the
escaped form; that assertion never matched the oracle, so it is corrected there
rather than worked around, with `.`, `..`, `.5` and a round-trip added beside
it.

### R24-F. `regexp-opt` built the right language in the wrong shape — ✅ FIXED

```text
                                    emacs 31.1              elisprs (before)
(regexp-opt '("a" "b" "c"))         "[abc]"                 "\(?:a\|b\|c\)"
(regexp-opt '("ab" "ac"))           "\(?:a[bc]\)"           "\(?:ab\|ac\)"
(regexp-opt '("cat" "cot" "cut"))   "\(?:c\(?:[aou]t\)\)"   "\(?:cat\|cot\|cut\)"
(regexp-opt '("foo" "foobar"))      "\(?:foo\(?:bar\)?\)"   "\(?:foo\|foobar\)"
(regexp-opt '("ad" "d"))            "\(?:a?d\)"             "\(?:ad\|d\)"
```

Joining with `\|` matches the same strings, so nothing failed — but the output
is observable wherever a caller inspects or composes it. `regexp-opt-group` and
`regexp-opt-charset` are ported from regexp-opt.el. The charset walk goes over
the sorted character list rather than a char-table, which is the same traversal
(`map-char-table` does not exist here) and keeps the rule that a run becomes a
RANGE only above three characters — `(?a ?b ?c)` is `"[abc]"`, `(?a ?b ?c ?d)`
is `"[a-d]"`.

That closes the `rx` `or` gap R23 left open, and two more came with it. Nested
`or`s flatten, and branches that all denote character SETS merge into one, so
`(rx (or (any "a-z") (any "0-9")))` is `"[0-9a-z]"`. The `or` rendering is
deliberately NOT the `any` one: `(rx (or "a" "b" "c"))` is `"[abc]"` where
`(rx (in "abc"))` is `"[a-c]"` — `regexp-opt` sorts but does not condense.

Making that visible needed the precedence rule too: alternation binds loosest,
so it is BARE when alone — as the whole `rx`, inside `group`, under
`rx-to-string` with NO-GROUP, however deeply nested in single-element sequences
— and takes a shy group only when it has a sibling or a quantifier.

### R24-G. `re-search-backward` searched forwards — ✅ FIXED

```text
(with-temp-buffer (insert "aaa") (goto-char 4)
  (list (re-search-backward "a+" nil t) (match-beginning 0) (match-end 0)))
  emacs 31.1   (3 3 4)
  elisprs      (1 1 4)

… the same from (goto-char 3)
  emacs 31.1   (2 2 3)
  elisprs      (nil …)          ; no match found at all
```

It collected non-overlapping FORWARD matches and kept the last one ending at or
before point. Emacs tries START positions from point downwards and takes the
first that matches, and bounds the match END at the position the search started
from — the second line is that bound: at start 2 an unbounded `a+` would reach
4, past where the search began. BOUND was ignored entirely, where
`search-backward` already honoured it for a literal search.

### Still open

- **Generators** — unchanged from R23, including the measured size of what a
  faithful `generator.el` CPS transform costs and why a partial one is the
  wrong answer.
- **`eq` on floats** — decided in R23-F with the measurement; the precondition
  for revisiting is a collector.
- **No unibyte/multibyte string distinction** — unchanged from R22.
- **The arena has no collector** — unchanged from R23.
- **`(expand-file-name "~user/x")`** — `~` expands through `$HOME`, but a
  `~USER` prefix needs a passwd lookup and is left as-is. Named here because
  the rest of `expand-file-name` is now exact, so this is the only remaining
  hole in it.
- **Variable watchers.** `add-variable-watcher`, `remove-variable-watcher` and
  `get-variable-watchers` are void. Found in this round's sweep and NOT
  implemented, deliberately: Emacs notifies from `set_internal`, which covers
  five operations — `set`, `let`, `unlet`, `makunbound`, `defvaralias` — and a
  version that hooks only the `SETVAR` op would answer correctly for `setq` and
  silently miss every `let`-binding of a watched variable, which is worse than
  the function being absent. The re-entrancy is the same shape R23-E solved
  (the watcher is elisp, and `set_value` runs inside the host borrow), and so
  is the fix: a cheap host-side "this symbol has watchers" set, with the
  notification run outside the borrow. What is missing is the five call sites,
  not the mechanism.
- **A byte-compiled object cannot print as one.** `(advice-member-p 'm 'f)`
  answers the advice OBJECT, and Emacs prints it as `#[128 "\304\300\"\207" …]`
  where elisprs prints an interpreted closure. The BEHAVIOUR agrees — the
  member test, the removal, and what the advised function returns all match —
  and elisprs has no byte-code objects to print, so this is a representation
  difference rather than a gap to close.

## Round 25 — the tier gate, measured by lifting it

Round 23 (R23-G) reported that elisprs reaches no native code because
`is_block_eligible_op_at` answers `global_extension_for(id).is_some()` for an
extended op and elisprs registers no `JitExtension` at all. That reading was
right, and it made elisprs look like the one frontend whose tier gate is a
*registration* rather than a representation problem. This round registered one
to find out. It is not: the registration is only the first of five layers, and
the ones underneath it are representation after all.

Everything below was measured by building the experiment, not by reading
`jit.rs`. The experimental `JitExtension` is NOT landed — see the end.

### R25-A. Registering an extension does lift the `Op::Extended` gate — measured

A `JitExtension` whose `can_jit` claims elisprs's thirteen extended-op ids
(`host::ops`), registered with `register_global_extension` at host init:

```text
                             before                    after
block-ineligible ops         Extended       8          ExtendedWide   2
                             ExtendedWide   2          LoadUndef      1
                             LoadUndef      1
```

`Extended` leaves the list. `can_jit` alone does it — the static check never
calls `emit_extended`. So the first layer really is a registration.

### R25-B. `Op::ExtendedWide` cannot be lifted at all — measured

It stayed ineligible with the extension registered, and the source says why:
the eligibility check tests `if let Op::Extended(id, _) = op`, which does not
match `ExtendedWide`, so it falls through to the allow-list, which does not
contain it; and the Cranelift block codegen has **no `Op::ExtendedWide` arm at
all**. No frontend can register its way past that.

elisprs emits `ExtendedWide` for `LETBIND`/`UNBIND` — i.e. for every `let`, and
so for every function body. A loop written with `let`-bound locals can never be
block-compiled. The `defvar`-only loop below exists solely to get past it.

### R25-C. A third gate, and this one WAS ours — ✅ FIXED

With `Extended` lifted and `let` avoided, one op remained ineligible
(`LoadUndef`, sitting after the loop, outside the body) — and yet the body was
still `trace-eligible=false`. The reason is fusevm's boolean rule: a `Value::Bool`
has no kind in the tier's lattice, so it may only be produced when the very next
op consumes it (`bool_is_consumed_in_place` — `JumpIfTrue`, `JumpIfFalse` or
`Pop`). elisprs emitted

```text
0023  NumLt
0024  Extended(0, 0)      ; TRUTHY
0025  JumpIfFalse(42)
```

so `NumLt` was refused as a bool producer, and with it the whole body.

The `TRUTHY` was redundant on its own terms: it maps an elisp value to
`Bool(non-nil)`, and `NumLt` has already pushed a `Value::Bool`, for which that
is the identity. Eliding it after a native comparison flips the body:

```text
loop @20   trace-eligible=false traced=false     (before)
loop @20   trace-eligible=true  traced=false     (after)
```

That is the first `trace-eligible=true` elisprs has produced. The elision is
landed on its own merits — it also removes a host round-trip per condition
evaluation, worth ~2% on a conditional-heavy loop (7.33 s → 7.17 s best-of-three
over 400 000 iterations with two conditionals each; the arms overlap, so treat
it as small-but-real rather than as a headline).

### R25-D. `traced` stayed false, and the value model is why

`trace-eligible=true` is a static verdict. No trace was installed, and it would
not have compiled if one had been: the experimental `emit_extended` declines,
and nothing sound could replace it. The JIT's abstract value model is

```rust
enum JitTy { Int, Float }        // the abstract stack's element kind
enum JitResult { Int(i64), Float(f64) }
```

There is no lane for `Value::Obj`, `Value::Str`, `Value::Bool` or
`Value::Undef`. Two consequences, both source-verified at their sites:

- **`Op::LoadConst` of a non-scalar aborts codegen.** Both the constant-folding
  path (`simulate_one_op`) and the block codegen match `FuseValue::Int`/`Float`
  and `_ => return None` on anything else. Every elisprs variable reference is
  `LoadConst(SYMBOL-HANDLE); Extended(GETVAR)`, and that constant is a
  `Value::Obj`. So compilation aborts one op *before* the extension is ever
  consulted.
- **An extension cannot introduce a boxed value into the scalar lane.** The one
  escape hatch, `ExtJitCtx::call_host`, passes and returns `i64`. A `GETVAR`
  lowered that way would have to push an encoded elisp value as `JitTy::Int` —
  and the very next `Op::Add` emits a raw `iadd` with no tag check, so `(+ s i)`
  would add the encodings. Silently wrong, which is worse than not compiling.

So `emit_extended` has no sound implementation for `GETVAR`, `SETVAR`, `CALL`
or `TRUTHY`: each moves arbitrary elisp values, and the tier has nowhere to put
one.

### R25-E. What the extension is NOT landed

Registering it would make `is_block_eligible` answer true for chunks that then
fail codegen at the first `LoadConst` of a symbol — fusevm would attempt a
compile on every hot chunk and throw it away. That is a pessimization with no
benefit, so the experiment was reverted after measuring. Only R25-C is landed.

### What would actually unlock the tier

Not a registration. Lexical variables would have to live in fusevm SLOTS
(`Op::GetSlot`/`Op::SetSlot` — accepted by both tiers) rather than in `Scope`
nodes on the host, so that a numeric loop body lowers to `GetSlot; LoadInt;
NumLt; JumpIfFalse; …; SetSlot` with no extended op and no `Obj` constant. That
is a compiler change with an escape analysis attached: a variable captured by a
closure, referenced dynamically, or `special` cannot be a slot. It is real work
with a real payoff and it is not in this round.

### Not done, with the measurement rather than an intention

- **`LoadUndef` in an if-without-else body.** Genuinely block-ineligible, and
  `Op::LoadFalse` is eligible and is also nil here (`is_nil` accepts both
  `Value::Undef` and `Value::Bool(false)`). But swapping the two changes what
  `(if c t)` returns when the test fails, and `Value::Undef` is matched
  *specifically* — without `Bool(false)` beside it — at 39 sites across
  `builtins.rs` and `host.rs`, out of 221 mentions. That is a change to the
  representation of nil, the most pervasive value in the language, for no
  observable gain while R25-B and R25-D stand. Measured and declined; it becomes
  worth doing only after the slot work above.

## Round 26 — the surfaces round 24's sweep had not reached

Reference: **GNU Emacs 31.1**; see round 22's header. Round 24 swept file names,
buffers, errors, obarrays, `map`/`seq` and regexps. This round took the areas it
had left: buffer-local variables, `cl-loop`'s fuller clause set, `seq`/`map`
across all three sequence types, `save-match-data`, `format-time-string`'s
breadth, `syntax-ppss`, abbrev tables and overlays.

```text
buffer-local variable semantics            20 forms   1 divergence (a void fn)
cl-loop clauses + seq/map on 3 seq types   49 forms   1
save-match-data + format-time-string       31 forms   3
syntax-ppss / parse-partial-sexp            6 forms   0
overlays + abbrev tables                   20 forms  14
```

A third probe-method lesson, after round 24's two: `(cl-loop with a = 1 with b =
2 collect (+ a b) into r finally return r)` hung the driver, and it is not a
bug — a `cl-loop` with no termination clause is an infinite loop in Emacs too.
The probe was wrong, not the engine. It cost a timeout to find out, which is
cheaper than the alternative of reporting it.

### R26-A. `cl-loop`'s hash-table iteration ran backwards — ✅ FIXED

```text
(cl-loop for k being the hash-keys of H collect k)
  emacs 31.1   (a b c)
  elisprs      (c b a)
```

The clause built its tail from `hash-table-keys`, which reports
REVERSE-insertion order. That is Emacs's own behaviour for that function and
elisprs already matched it — verified directly rather than assumed, because the
first reading of the sweep had it backwards:

```text
(:keys (c b a) :values (3 2 1) :maphash (a b c))
```

So the bug was routing an iteration that must follow the table's order through a
function that deliberately does not. It walks `maphash` order now. The first
attempt at this "fixed" `hash-table-keys` instead, which would have broken a
function that was right; the entry is here partly to record that the two orders
genuinely differ and neither is a mistake.

Walking PAIRS rather than keys also fixed the other direction of `using`:

```text
(cl-loop for v being the hash-values of H using (hash-keys k) collect (cons k v))
  emacs 31.1   ((a . 1) (b . 2))
  elisprs      ((nil . 2) (nil . 1))
```

Only the key-iteration companion was wired, because it could reach the value
with `gethash`; there is no `gethash` from a value back to a key.

### R26-B. `format-time-string`'s week directives and case flags — ✅ FIXED

`%G`, `%g`, `%V`, `%U`, `%W` and `%C` passed through as literal text, and `^`/`#`
were parsed and discarded.

`%G`/`%g`/`%V` are the ISO 8601 week-based year and week, which are NOT the
calendar year and week: a week runs Monday to Sunday and belongs to the year
containing its Thursday, so 2024-01-01 (a Monday) is week 01 of 2024 while
2023-01-01 (a Sunday) is week 52 of 2022, and a year has 53 ISO weeks when it
starts on a Thursday or is a leap year starting on a Wednesday. `%U`/`%W` are
the simpler thing they are often confused with — weeks from the first Sunday and
the first Monday, days before it being week 00. On 2024-01-01 all three
disagree: `%U %W %V` is `00 01 01`.

`^` upcases; `#` "changes case", which Emacs resolves as *upcase unless the text
is already caseless-or-upper* — `%#a` is `THU` and `%#p` is `am`, not the
swap-case that glibc's `#` does. A field width also right-aligns a STRING
directive (`%^10a` is `"       THU"`), which only the numeric ones honoured.

Checked on 462 timestamps: every 1–4 January and 29–31 December from 1970
through 2035, which is exactly where the week-based year and the calendar year
disagree. 0 divergences.

### R26-C. Overlays — ✅ ADDED

The whole family was void. An overlay is not a text property with a different
spelling: it is an OBJECT over a buffer range, so it survives the text under it
changing, both ends move with edits, and deleting it DETACHES it rather than
clearing anything — the object stays `overlayp`, its ends and buffer read nil,
and `move-overlay` puts it back.

`OverlayData` mirrors `MarkerData`: the range and the two advance flags live
behind an `Rc` shared between the `Obj::Overlay` and the owning buffer's list,
so the existing `adjust_for_insert`/`adjust_for_delete` move every overlay in
the pass they already make over every marker. The advance flags are exactly a
marker's insertion type applied per end, which is why the four insertion cases
fall out of `adj_ins` unchanged:

```text
overlay (2 4), insert "XY" at 2, default   -> (2 6)   text lands INSIDE
                          FRONT-ADVANCE    -> (4 6)   text lands outside
overlay (2 4), insert "XY" at 4, default   -> (2 4)   text lands outside
                          REAR-ADVANCE     -> (2 6)   text lands INSIDE
```

Measured, not assumed: `overlays-at` covers `start <= POS < end`, so an overlay
ending at POS does not cover it; an EMPTY overlay is still reported by
`overlays-in`, including when BEG equals END; `overlay-properties` is
newest-first but re-putting a property keeps its position; `make-overlay` swaps
an inverted pair; and `next-overlay-change` answers `point-max` when there is no
next change.

`copy-overlay`, `overlay-recenter` and `remove-overlays` are the subr.el layer.
`remove-overlays` is why `copy-overlay` is needed at all: an overlay that only
partly overlaps the range is MOVED out of it, and one that SPANS the range is
split in two, rather than deleted.

One placement note for future prelude work, since it cost a debugging cycle:
these definitions sit after `save-excursion`'s, because the prelude is loaded in
order and `remove-overlays` uses that macro — a macro used above its own
definition compiles as a CALL and fails at load with "special form … not yet
lowered".

### Swept clean

- **Buffer-local variables**, 19 of 20: `make-local-variable`, `setq-local`,
  `defvar-local`, `make-variable-buffer-local`, `kill-local-variable`,
  `setq-default`, `default-value`, `buffer-local-value`, `local-variable-p`,
  `local-variable-if-set-p`, and `let` over a buffer-local binding the local
  slot rather than the global default.
- **`syntax-ppss` and `parse-partial-sexp`**, 6 of 6, including the depth,
  string-terminator and open-paren-list fields.
- **`save-match-data`**, including that it restores on a non-local exit.
- **`cl-loop`**, 26 clause forms; **`seq`/`map`**, 23 forms across list, vector
  and string.

### Still open

- **Abbrev tables**, partial. `define-abbrev-table` answers its own name where
  Emacs answers nil; `abbrev-table-p` and `abbrev-expansion` are void; and
  `make-abbrev-table` answers a vector where Emacs answers an obarray
  (`#<obarray n=1>`) — an abbrev table IS an obarray there, so closing this
  means building it on `obarray-make` rather than adding the two functions.
- **`buffer-local-variables`** is void. Its value is the buffer's whole
  local-variable alist, whose LENGTH in Emacs is dominated by the built-in
  buffer-locals (20 in a fresh temp buffer) — a number elisprs cannot match
  without modelling those, so the honest form of this gap is "the function is
  absent", not "the function is wrong".
- Everything named in rounds 23-25 that is still open there — generators, `eq`
  on floats, the unibyte/multibyte distinction, the missing collector, `~USER`
  expansion, and variable watchers.

### Variable watchers, re-measured

Round 24 recorded these as needing five call sites. That was right but understated
the difficulty, and this round measured what the `let` path actually demands:

```text
(setq w 5)          -> watcher runs BEFORE the store: (symbol-value 'w) is still 0
(let ((w 9)) nil)   -> TWO notifications, (w 9 let nil) then (w 0 unlet nil)
(makunbound 'w)     -> operation `makunbound', and `boundp' is still t inside
a watcher that signals -> the assignment is ABANDONED; w keeps its old value
```

So the notification is synchronous, happens before the change, and is a barrier
that can cancel it. A queue drained after the fact — the obvious way to get
around the host borrow — is therefore wrong in all three respects. The
notification has to happen with the borrow released at each of `set_value`,
`specbind`, `unbind_to` and `makunbound`; `specbind`/`unbind_to` are single
choke points, but `unbind_to` also runs during ERROR UNWINDING, where calling
elisp that may itself signal is the hazardous part. That is the work, and it is
still not done.

## Round 27 — `cl-member` is `memql`, and the regexp reader's own diagnostics

**Oracle for this round: GNU Emacs 31.1.** The pinned oracle is 30.2 (top of
this file) and `scripts/fuzz_parity.sh` still refuses anything else without
`EMACS_VERSION_EXPECT`; 30.2 was not installed on the machine this round ran on,
so every measurement below was taken against 31.1 with that override. That is
only sound where the two agree, so each finding names the upstream source it was
checked against on the **emacs-30** branch as well — `regex-emacs.c` and
`cl-seq.el`'s `cl-member` are byte-identical on those lines across 30 and 31, so
the expectations hold for the pinned oracle. Nothing here was retargeted to 31.

Two fuzz runs: 3 000 forms at seed 20260829 and 8 000 forms at seed 777, depth 4.
Almost every divergence either run reports is the documented `split-string` /
`end-of-file` drift below, which is why they were run against 31.1 in the first
place. What was left came down to two mechanisms, and closing them took the
counts to the drift floor:

| run | before | after | what remains |
|---|---|---|---|
| `-n 3000 -s 20260829` | 10 | 9 | 9 `split-string` drift |
| `-n 8000 -s 777 -d 4` | 20 | 18 | 17 `split-string` drift, 1 `end-of-file` drift |

### R27-A. ✅ FIXED — `cl-member` with no keywords is `memql`, not a lisp walk

`cl-seq.el` (identical on emacs-30 and emacs-31):

```elisp
(defun cl-member (cl-item cl-list &rest cl-keys)
  (if cl-keys
      (cl--parsing-keywords (:test :test-not :key :if :if-not) ()
	(while (and cl-list (not (cl--check-test cl-item (car cl-list))))
	  (setq cl-list (cdr cl-list)))
	cl-list)
    (memql cl-item cl-list)))
```

The no-keyword path is not a shortcut, it is the contract: `memql` walks the
list in C, and `CHECK_LIST_END` names the WHOLE list in the `wrong-type-argument`
data. elisprs ran the lisp walk in both cases, so it stopped on the dotted tail
and named that instead — and `cl-set-difference`, `cl-intersection`, `cl-union`
and `cl--adjoin` route a numeric element's comparison through `cl-member`, so
they can inherit it. `cl-set-difference` is where both fuzz runs found it;
`cl-intersection` and `cl-union` take `(length LIST2)` first, so their dotted
list is caught before `cl-member` is reached and they were already right.

| form | Emacs | elisprs before |
|---|---|---|
| `(cl-member 1 '(2 . 3))` | `(wrong-type-argument listp (2 . 3))` | `… listp 3` |
| `(cl-member 3 '(1 2 . 3))` | `… listp (1 2 . 3)` | `… listp 3` |
| `(cl-set-difference '(1 2) '(3 . 4))` | `… listp (3 . 4)` | `… listp 4` |
| `(cl-set-difference '(3.14 nil) (cons (ftruncate 9.3e+18) (max-char)))` | `… listp (9.3e+18 . 4194303))` | `… listp 4194303` |

The keyword path still names the tail, on both engines — the two are *supposed*
to disagree, which is why `(cl-member 1 '(2 . 3) :test #'eql)` is unchanged. So
are `cl-intersection` and `cl-union`, which walk their own list in lisp before
they reach `cl-member`. Regression test: `tests/parity_list_walks.rs`,
`cl_member_without_keywords_is_memql`.

### R27-B. ✅ FIXED — `\N` was never validated, so the crate's wording leaked

`regex-emacs.c` rejects a back reference at COMPILE time, two ways:

```c
	    regnum_t reg = c - '0';

	    if (reg > bufp->re_nsub || reg < 1
		/* Can't back reference to a subexp before its end.  */
		|| group_in_compile_stack (compile_stack, reg))
	      FREE_STACK_RETURN (REG_ESUBREG);
```

`REG_ESUBREG` is `"Invalid back reference"`. elisprs passed `\1`..`\9` straight
through to fancy-regex, so the first shape surfaced the *crate's* text inside the
elisp error data and the second was not diagnosed at all:

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(string-match "\\1" "")` | `(invalid-regexp "Invalid back reference")` | `(invalid-regexp "Error compiling regex: Invalid back reference to group 1")` |
| `(string-match "\\9" "")` | same | `… "Parsing error at position 6: Invalid back reference"` |
| `(string-match "\\(?:a\\)\\1" "a")` | same | `… "Error compiling regex: …"` |
| `(string-match "\\(a\\1\\)" "aa")` | same | `nil` — compiled, `1` read as a literal |
| `(string-match "\\(\\1\\)" "")` | same | `nil` |

The translator now tracks Emacs's `bufp->re_nsub` and its compile stack. Two
things fell out of doing that faithfully:

* **An explicit number only ever RAISES the counter.** `re_nsub` is a running
  maximum and a plain `\(` takes `++re_nsub`, so a number BELOW the count
  reached so far leaves it alone. The translator set its counter to `N + 1`
  unconditionally, so a later plain group reused a number already taken and
  `match-data` lost a register: `\(a\)\(b\)\(?1:c\)\(d\)` on `"abcd"` is
  `(0 4 2 3 1 2 3 4)` in Emacs and was `(0 4 2 3 3 4)` here.
* **A back reference names an Emacs group number**, and fancy-regex numbers its
  captures positionally, so `\N` has to be remapped to the emitted group's
  position — `\(?3:a\)\3` has one emitted group, numbered 3 there and 1 here,
  and passing `\3` through made the crate refuse the pattern outright. A number
  explicit numbering skipped over (`\(?2:a\)\1`) is a register no group ever
  writes, and Emacs's `duplicate` on an unset register always fails, so it
  compiles to something that cannot match.

Regression tests: `tests/parity_fuzz_findings.rs`,
`backreference_validity_is_a_compile_error`; and
`tests/parity_explicit_group_numbers.rs`,
`an_explicit_number_below_the_count_does_not_rewind_it` /
`back_references_are_remapped_to_the_emitted_group`.

### R27-C. ✅ FIXED — a character alternative's three other diagnostics

Found by probing around R27-B rather than by the fuzzer, and in the same reader.

**`Premature end of regular expression`.** Emacs reads a range's two characters
as soon as a member is followed by `-`:

```c
		if (p < pend && p[0] == '-' && p[1] != ']')
		  {
		    /* Discard the '-'. */
		    PATFETCH (c1);
		    /* Fetch the character which ends the range. */
		    PATFETCH (c1);
		  }
```

`PATFETCH` on an exhausted pattern is `REG_EEND`, so `[a-` and `[]-` report that
— not the unmatched-bracket message the member loop would give one turn later.
But only there: the range is consumed *whole*, so the trailing `-` of `[a-b-` is
read as an ordinary member on its own turn and that pattern IS `REG_EBRACK`, and
a class `continue`s the loop before the range check so `[[:alpha:]-` is
`REG_EBRACK` too. elisprs answered `Unmatched [ or [^` for all four — right for
the last two by accident, since it had no range fetch to run out of.

**`Invalid character class name`.** `re_wctype` knows exactly 17 names and
returns `RECC_ERROR` for anything else, which is `REG_ECTYPE`; it does not fall
back to treating the text as ordinary members. elisprs kept the unknown name as
literal class-body text, so `[[:foo:]]`, `[[:Alpha:]]`, `[[:alpha :]]` and
`[[::]]` all compiled and matched something. The name check is exact — no case
folding, no trimming — and it runs before the unterminated-alternative check, so
`[[:foo:]` is `REG_ECTYPE` and not `REG_EBRACK`.

**`[:NAME:]` needs a real terminator.** `re_wctype_parse` returns -1 — the `[` is
an ordinary member — when fewer than four characters remain or there is no `:]`
within the count it is allowed to scan. elisprs scanned to the first `]` instead,
which turned `[[:a]b]` into a class and swallowed the rest of the pattern:
`(string-match "[[:a]b]" "b")` answered 0 where Emacs answers nil, because in
Emacs the alternative is `{[, :, a}` followed by the literals `b]`.

One more fell out of the same rewrite: a `]` that is not the terminator is a
member and can open a range, so `[]-a]` is `]` through `a`. It was emitted
unescaped, which the crate reads as the terminator, so the range became two
separate members and stopped matching `^`. Members now go through one
`push_member`, which escapes `\`, `[` and `]` alike. Regression test:
`tests/parity_fuzz_findings.rs`, `character_alternative_diagnostics_match_emacs`.

### Residue this round did NOT close

- **`cl-member`'s `:if` / `:if-not` keywords.** *(Closed in round 28, R28-A.)* `cl--parsing-keywords` lists them
  on both emacs-30 and emacs-31 even though the docstring does not, and
  `cl--check-test-nokey` consults `cl-if` when `cl-test` is nil:
  `(cl-member 1 '(1 2) :if #'cl-evenp)` is `(2)` in Emacs and `(1 2)` here.
  elisprs's `cl--seq-match` has no `if`/`if-not` clause and is called from
  thirteen sites, so closing this is a change to the whole keyword-parsing
  helper, not to `cl-member`.
- **`cl-nunion`, `cl-nintersection`, `cl-nset-difference`, `cl-nsubst` are
  void.** *(Closed in round 28, R28-D.)* In Emacs each is a two-line delegation to its non-destructive
  counterpart (`cl-seq.el`), and elisprs already has all four counterparts plus
  the sibling `cl-nset-exclusive-or` / `cl-nsubstitute`. Measured, not fixed.
- **Ninety-eight other names present in Emacs and void here**, from a sweep of
  every `cl-*` / `seq-*` / `string-*` / `hash-table-*` / `obarray-*` function
  interned after `(require 'cl-lib)`: the 21 remaining `c[ad]{3,4}r` accessors,
  `cl-mapc` / `cl-mapl` / `cl-mapcon`, `cl-copy-seq`, `cl-svref`,
  `cl-tree-equal`, `cl-get`, `cl-gentemp`, `cl-random` and its state functions,
  `seq-copy`, `seq-random-elt`, `hash-table-contains-p`, `obarray-clear` /
  `obarray-remove` / `obarray-size`, and the `cl-generic` / `cl-print` /
  `cl-struct` machinery. The list is reproducible: intern the names under Emacs,
  then `(fboundp …)` each under `elisp`.
- **A backreference to a group Emacs's register shares between two
  explicitly-numbered groups** picks the last emitted one here. Emacs has a
  single register per number and elisprs has two distinct fancy-regex groups, so
  no positional mapping can be right for both branches.

## Round 28 — round 27's residue: `:if`, the void cl-lib names, and aliases of intercepted primitives

**Oracle: GNU Emacs 31.1**, for the same reason as round 27. Every definition
ported here — `cl--parsing-keywords`, `cl--check-test-nokey`,
`cl--check-match`, `cl-tree-equal`, the `cl-map*` family, the destructive set
operations, subr.el's `c[ad]+r` accessors and gv.el's alias rule — was read
from the 31.1 sources and is unchanged from emacs-30 on those lines.

### R28-A. ✅ FIXED — `:if` / `:if-not` reached no keyword entry point

Round 27's first residue item. `cl--parsing-keywords` binds `cl-if` for every
function whose keyword list names it, and `cl--check-test-nokey` is

```elisp
(cond (cl-test (eq (not (funcall cl-test ,item ,x)) cl-test-not))
      (cl-if (eq (not (funcall cl-if ,x)) cl-if-not))
      (t (eql ,item ,x)))
```

The prelude's `cl--seq-match` had only the first and last clauses, so
`(cl-member 1 '(1 2 3) :if #'cl-evenp)` was `(1 2 3)` where Emacs answers
`(2 3)`, and the same for `cl-assoc`, `cl-rassoc`, `cl-position`, `cl-count`,
`cl-find`, `cl-remove` and `cl-substitute`. It also let `:test` win over
`:test-not`; `cl--parsing-keywords` moves `:test-not`'s function INTO `cl-test`,
so the negated keyword wins — `(cl-member 2 '(1 2 3) :test #'< :test-not #'<)`
is `(1 2 3)`, not `(3)`. `cl--test-fn` now builds the cond once per call from
the keys, and `cl-sublis`, whose private copy disagreed on that precedence too,
uses it. Regression test: `tests/parity_cl_seq_keywords.rs`,
`if_and_if_not_keywords_reach_the_keyword_entry_points`.

### R28-B. ✅ FIXED — the `c[ad]+r` family: void names, closure arity, invalid places

| form | Emacs | elisprs before |
|---|---|---|
| `(caaaar '((((1)))))` | `1` | `(void-function caaaar)` |
| `(cadr)` | `(wrong-number-of-arguments (1 . 1) 0)` | `… #[(x) ((car (cdr x))) (t)] 0)` |
| `(symbol-function 'cl-caddr)` | `caddr` | `#[(x) ((caddr x)) (t)]` |
| `(setf (caaaar x) 9)` | sets it | `Invalid place expression` |
| `(setf (cl-caddr x) 9)` | sets it | `Invalid place expression` |

subr.el defines each composition as byte-compiled Lisp, so a wrong count is
exec_byte_code's `(1 . 1)`. They are now one Rust walker (`builtins::cxr`)
instantiated per name and listed in `LISP_LEVEL_ARITY`; the `cl-` names are
`defalias`es; `setf` treats any `c[ad]+r` head as set{car,cdr} of the accessor
made of the remaining letters (what subr.el's compiler macro reduces it to) and
follows a function alias as gv.el:112 does. Regression test:
`every_cxr_composition_exists_is_a_place_and_reports_byte_code_arity`.

### R28-C. ✅ FIXED — an alias of an intercepted primitive was not callable

Found while porting `cl-multiple-value-call`, which cl-lib.el defines as
`(defalias 'cl-multiple-value-call #'apply)`. `host::call_function` intercepts
`apply`, `mapcar`, `sort`, `gethash` and the rest by NAME and registers a
placeholder subr body for each; an alias missed the name match, resolved to the
placeholder, and failed with elisprs's internal "called through its subr body"
error. Any `(defalias 'my-map 'mapcar)` hit it. The subr branch now dispatches a
placeholder through its target's name, after checking arity against the alias,
so `(my-map #'1+)` still reports `(wrong-number-of-arguments my-map 1)`.
Regression test: `tests/parity_functions_and_errors.rs`,
`an_alias_of_an_intercepted_primitive_is_callable`.

### R28-D. ✅ FIXED — void cl-lib / seq names from round 27's sweep

Ported: `cl-mapc`, `cl-mapl`, `cl-mapcon`, `cl-maplist` over several lists (it
took one), `cl-nunion`, `cl-nintersection`, `cl-nset-difference`, `cl-nsubst`,
`cl-tree-equal` (with `cl--parsing-keywords`' "Bad keyword argument" check),
`cl-copy-seq`, `cl-svref`, `cl-get` and its `put` place,
`cl-multiple-value-list` / `-apply` / `-call`, `seq-copy`, `seq-random-elt`.
Regression tests: `destructive_set_operations_and_tree_equal`,
`cl_mapping_family`, `cl_aliases_and_seq_copy`.

### Still open after round 28

Rerunning round 27's sweep (every `cl-*` / `seq-*` / `string-*` /
`hash-table-*` / `c[ad]+r` name `fboundp` under `emacs -Q` after
`(require 'cl-lib)`, then `(fboundp …)` under `elisp`) still leaves, among others, the `cl-generic`
dispatch internals, `cl-print`, `cl-struct-define`, `cl-tagbody` / `cl-prog`,
`cl-defsubst`, `cl-define-compiler-macro`, `cl-with-gensyms` / `cl-once-only`,
`cl-random` and its state, `cl-gentemp`, the `string-*rectangle` /
`string-glyph-*` / multibyte editing helpers, and `hash-table-contains-p`,
which is new in 31 and absent from the pinned 30.2 oracle.

## Round 29 — backquote as data, PRINTCHARFUN, macro environments, and round 28's cl-lib residue

**Oracle: GNU Emacs 31.1.** Every definition ported here was read from the 31.1
sources (`backquote.el`, `subr.el`, `macroexp.el`, `cl-macs.el`,
`cl-extra.el`, `cl-lib.el`, `pcase.el`) and every expected value was taken from
`emacs -Q --batch` on 31.1.

### R29-A. ✅ FIXED — PRINTCHARFUN and `standard-output` were ignored

`princ`, `prin1`, `print` and `terpri` wrote to stdout whatever their
PRINTCHARFUN was, and binding `standard-output` did nothing:

| form | Emacs | elisprs before |
|---|---|---|
| `(let (acc) (princ "ab" (lambda (c) (push c acc))) acc)` | `(98 97)` | `nil` (and `ab` on stdout) |
| `(with-temp-buffer (princ "hi" (current-buffer)) (buffer-string))` | `"hi"` | `""` |
| `(terpri nil t)` | a newline only off column 0 | `wrong-number-of-arguments` |
| `(write-char ?k)` | `k` | `void-function` |

The destination is now resolved as print.c's `PRINTPREPARE` does (nil →
`standard-output`, t → stdout, buffer, marker, anything else called per
character), `with-output-to-string` is subr.el's buffer-backed macro, `terpri`
takes ENSURE (`bolp`, or the last byte written to stdout), and `write-char`
exists. Regression test: `tests/parity_printcharfun.rs`.

### R29-B. ✅ FIXED — `macroexpand`'s ENVIRONMENT argument was ignored

`(macroexpand '(go x) (list (cons 'go (lambda (l) (list 'throw l)))))` is
`(throw x)` in Emacs and was `(go x)`; a `(NAME . nil)` entry did not stop
expansion; `macroexpand-all` did not bind `macroexpand-all-environment`. All
three entry points now consult `(assq HEAD ENVIRONMENT)` first, as
macroexp.el's `macroexpand-1` does. `cl-tagbody` depends on it. Regression
test: `tests/parity_macro_environment.rs`.

### R29-C. ✅ FIXED — backquote was expanded by the reader

`` `X `` became `cons`/`append` calls at read time, so:

| form | Emacs | elisprs before |
|---|---|---|
| `` (car '`(a ,b)) `` | `` \` `` | `cons` |
| `` (let ((x 'y)) ``(a ,,x)) `` | `` `(a ,y) `` | `(cons 'a (cons y nil))` |
| `` (macroexpand '`(a ,@b c)) `` | `(cons 'a (append b '(c)))` | the form unchanged (already expanded) |

The reader now produces `` (\` X) `` / `(\, X)` / `(\,@ X)`; `backquote-process`
is a port of backquote.el; the printer abbreviates `(\, X)` only inside a
backquote (print.c `new_backquote_output`); pcase compiles pcase.el's
`` \` `` QPAT pattern (conses, fixed-length vectors, `,PAT`, atoms). Nested
backquote is what cl-once-only is written in. Regression test:
`tests/parity_backquote_reader_constructs.rs`.

### R29-D. ✅ FIXED — `cl-loop`'s `for VAR = INIT` ran before the other clauses stepped

VAR was bound to INIT before the loop and reassigned after the body, so INIT
reading a variable of an earlier `for … in` clause saw nil on the first pass.
cl-macs.el sets it at the top of each iteration in clause order. Regression
test: `tests/parity_cl_loop_for_equals.rs`.

### R29-E. ✅ FIXED — round 28's void cl-lib names

Ported: `cl-with-gensyms`, `cl-once-only`, `cl-tagbody`, `cl-prog`,
`cl-prog*`, `cl-do-symbols`, `cl-do-all-symbols`, `cl-load-time-value`,
`cl-declare`, `cl-define-compiler-macro`, `cl-compiler-macroexpand`,
`cl-defsubst`, `cl-gentemp`, `cl-random`, `cl-make-random-state`,
`cl-random-state-p` (ran3, so `(cl-make-random-state 42)` yields Emacs's
sequence), `cl-float-limits` and its eight constants, `cl-floatp-safe`,
`hash-table-contains-p`, `cl-fresh-line`. Also: `gensym` formats a symbol
PREFIX with `%s`, `cl-gensym` takes an integer PREFIX as the number, and
`gensym-counter` is 0 after startup (Emacs's preloaded Lisp is byte-compiled,
so its macros never advance it). Regression test:
`tests/parity_cl_macs_remaining_surface.rs`.

`cl-defsubst` defines the function but not the inlining compiler macro
cl-macs.el attaches through `cl--defsubst-expand`; the rewrite changes how a
call is compiled, not its value.

### Still open after round 29

Round 27's sweep (every `cl-*` / `seq-*` / `string-*` / `hash-table-*` /
`c[ad]+r` name `fboundp` under `emacs -Q` after `(require 'cl-lib)`, then
`(fboundp …)` under `elisp`) went from 63 void names to 43. The remainder is
the `cl-generic` / `cl-find-method` dispatch internals, `cl-print-object` /
`cl-print-to-string-with-limit`, `cl-struct-define` /
`cl-struct-sequence-type`, the `cl-derived-type-class-*` accessors,
`cl-with-accessors`, `cl-iter-defun`, `cl-prettyexpand`, `string-edit`, the
`string-*rectangle` helpers, `string-glyph-compose` / `-decompose`, and
`string-make-unibyte` / `string-make-multibyte`.

## Round 30 — `cl-with-accessors`, and struct introspection by struct type

**Oracle: GNU Emacs 31.1.** Two names from round 29's void list, and the
struct introspection functions next to them. Definitions ported from the 31.1
`cl-macs.el`; expectations from `emacs -Q --batch` with `(require 'cl-lib)`.

### R30-A. ✅ FIXED — `cl-with-accessors` was void

Ported as cl-macs.el writes it: each `(NAME ACCESSOR)` binding becomes a
`cl-symbol-macrolet` entry `(NAME (ACCESSOR INSTANCE))` over a single
evaluation of INSTANCE (`cl-once-only`), so `setf`, `setq` and `cl-incf` on
NAME write through the accessor.

| form | Emacs 31.1 |
|---|---|
| `(cl-with-accessors ((a pt-x) (b pt-y)) p (setf a 10) (setq b (+ a b)) (list a b p))` | `(10 12 #s(pt 10 12))` |
| `(cl-with-accessors ((h car) (tl cdr)) (progn (cl-incf n) c) (cl-incf h) (list h tl c n))` | `(2 (2) (2 2) 1)` |
| `(cl-with-accessors () '(7) 3 4)` | `4` |
| `(macroexpand '(cl-with-accessors ((1 car)) x y))` | `(error "Malformed ‘cl-with-accessors’ binding: (1 car)")` |

### R30-B. ✅ FIXED — `cl-struct-sequence-type` was void, and slot info ignored `:type`

`cl-defstruct` did not record its `:type`, so there was nothing to answer
`cl-struct-sequence-type` from, and `cl-struct-slot-info` put `(cl-tag-slot)`
first for every struct:

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(cl-struct-sequence-type 'a2)` on `(:type list)` | `list` | `void-function` |
| `(cl-struct-slot-info 'a2)` on `(:type list)` | `((x nil))` | `((cl-tag-slot) (x nil))` |
| `(cl-struct-slot-info 'a3)` on `(:type vector) :named` | `((cl-tag-slot nil) (x nil))` | `((cl-tag-slot) (x nil))` |
| `(cl-struct-slot-offset 'a1 'q)` | `(cl-struct-unknown-slot a1 q)` | `(error "Invalid slot name: a1, q")` |
| `(cl-struct-slot-info 'nosuch)` | `(error "nosuch is not a struct name")` | `((cl-tag-slot))` |

The type is kept in `cl-struct--type` beside `cl-struct--base`; an unknown
struct is `cl--struct-get-class`'s error in all three functions.
Regression tests for both: `tests/parity_cl_macs_remaining_surface.rs`.

### Still open after round 30

Round 29's void list less `cl-with-accessors` and `cl-struct-sequence-type`
(the sweep was not re-run this round). `string-make-unibyte` /
`string-make-multibyte` stay void by design until strings carry a
unibyte/multibyte flag: elisprs's `string-to-unibyte` and friends are
identity functions today.

## Round 31 — search limits, `skip-chars`, the dynamic-only primitives, and the whitespace commands

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`, `lexical-binding` t). A seed-1
500-form fuzz corpus reported only `make-hash-table` / `split-string` oracle
drift, so this round came from hand-written probes of everyday forms.
Regression tests: `tests/parity_search_limits_and_whitespace.rs`.

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(narrow-to-region 1 4) (goto-char 1) (list (search-forward "c" nil t) (search-forward "a" nil t))` on `"abcabc"` | `(4 nil)` | `(4 5)` |
| `(re-search-forward "c\\'" nil t)` in the same narrowing | `4` | `7` |
| `(re-search-forward "\\`a" nil t)` at BEGV of `(narrow-to-region 4 7)` | `5` | `nil` |
| `(search-forward "a" 1)` with point at 4 | `(error "Invalid search bound (wrong side of point)")` | `(search-failed "a")` |
| `(search-forward "x" 0 t)` | the same error | Rust panic (`usize` underflow) |
| `(skip-chars-forward " " 3)` from 2 in `"a    b"` | `1` | `4` (LIM ignored) |
| `(skip-chars-forward "[:alpha:]")` on `"ab12"` | `2` | `1` (`[:alpha:]` read as literal characters) |
| `(forward-line 0)` mid-line | point at bol | point unmoved |
| `(forward-line -1)` on the first line | `-1` | `1` |
| `(let ((x 1)) (set 'x 2) x)` | `1` | `2` |
| `(let ((x 1)) (boundp 'x))` | `nil` | `t` |
| `(let ((print-gensym t)) (prin1-to-string (make-symbol "x")))` | `"#:x"` | `"x"` |
| `"a\ b"` (reader) | `"ab"` | `"a b"` |
| `(with-temp-buffer (delete-region 1 5))` | `(args-out-of-range #<buffer> 1 5)` | `nil` (clamped) |
| `(cl-check-type 1 string)` | `(wrong-type-argument string 1 1)` | `(wrong-type-argument string 1)` |

- **Searches ignored the narrowing.** search.c `search_command` defaults BOUND
  to ZV/BEGV, clamps an explicit one into the accessible portion and rejects one
  on the wrong side of point; the regexp engine is handed only BEGV..ZV, so the
  buffer anchors sit at the narrowing. All four searches (and NOERROR's
  move-to-limit) now share one `search_limit`.
- **`skip-chars-forward`/`-backward`** are a port of syntax.c `skip_chars`'s set
  parser (`^`, `[:class:]` through the regexp engine's classes, `\` quoting,
  ranges only between two characters, inverted range empty, unknown class an
  error) and its LIM clamping.
- **`set`/`symbol-value`/`boundp`** read and write the dynamic value only
  (data.c `Fset`/`Fsymbol_value`/`Fboundp`); variable references keep the
  lexical-first lookup.
- **`print-gensym`**: `#:` prefix for symbols not in the initial obarray, and a
  shared one is a `print-circle` label candidate.
- **Newly defined**, ported from the 31.1 lisp sources: `replace-regexp-in-region`,
  `replace-string-in-region`, `current-indentation`, `back-to-indentation`,
  `indent-to`, `delete-horizontal-space`, `delete-trailing-whitespace`,
  `fixup-whitespace`, `delete-indentation` / `join-line`, `delete-blank-lines`,
  `just-one-space`, `shell-quote-argument` (POSIX branch).

### Still open after round 31

- `print-gensym` + `print-circle` labels a symbol interned in a *private*
  obarray (`(intern "x" (obarray-make))`); Emacs does not (`SYMBOL_INTERNED_P`).
  The host does not track membership in private obarrays.
- Void: `move-to-column` (so `indent-line-to`), `current-word`,
  `thing-at-point`, `sort-lines`, `reverse-region`, `transpose-regions`,
  `flush-lines`/`keep-lines`, `tabify`/`untabify`, `encode-coding-string`.
- `(match-data)` after a buffer search returns integers; Emacs returns markers.

## Round 32 — the function cell, `last` on a cycle, the shared empty vector, and sort/tabify/line-filter commands

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`, `lexical-binding` t). Seeds
1/7/31/101 of the 500-form fuzz corpus reported 15/7/17/19 diverging forms;
everything outside the documented `make-hash-table` / `split-string` /
`end-of-file` 30→31 drift is fixed below, and the round-31 void list was
worked through. Regression tests: `tests/parity_sort_tabify_and_function_cells.rs`.

After both batches the same seeds report 15/7/17/8 (seed 101: 19 → 8), and seeds
202/303/404/505/606/707 went from 13/12/12/12/23/8 to 13/11/12/12/21/8. Every
remaining hit is the documented 30→31 drift except one `capitalize` plist-sharing
form (open, below).

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(last CYCLE)` | the cell `(nthcdr (1- (safe-length CYCLE)))` | hang |
| `(progn (defun f () 1) (fset 'f nil) (fboundp 'f))` | `nil` | `t` |
| `(fmakunbound 'f)` | `f` | void-function |
| `(functionp (symbol-function 'if))` | `nil` | `t` |
| `(eq (vector) [])` | `t` | `nil` |
| `(let ((print-circle t) (v (vector))) (prin1-to-string (list v v)))` | `"([] [])"` | `"(#1=[] #1#)"` |
| the same with `(make-string 0 ?a)` | `"(\"\" \"\")"` | `"(#1=\"\" #1#)"` |
| `(how-many "a" 9 1)` | counts 1..9 | `(error "Invalid search bound (wrong side of point)")` |

- **`last`** walked `cdr` until it stopped being a cons; subr.el's
  `(nthcdr (1- (safe-length list)) list)` terminates on a cycle.
- **A nil definition is an empty function cell** (data.c `Ffboundp` is
  `!NILP (function)`), so `fset` to nil unbinds, and `fmakunbound` is defined
  (`setting-constant` for `nil`/`t`, keywords allowed).
- **`functionp`** of a special-form subr object is nil (eval.c `FUNCTIONP`:
  `max_args != UNEVALLED`); the symbol case was already right.
- **Every empty vector is one object** (alloc.c `zero_vector`), like the empty
  string already was, and neither is a `print-circle` label candidate.
- **`how-many`** is the replace.el port: RSTART/REND ordered, `search-upper-case`.
- **Newly defined**, ported from the 31.1 sources (C ones against their
  editfns.c/indent.c contracts): `move-to-column` (so `indent-line-to`),
  `insert-buffer-substring`(`-no-properties`), `compare-buffer-substrings`,
  `point-min-marker`/`point-max-marker`, `point-at-bol`/`point-at-eol`,
  `current-word`, sort.el (`sort-subr`, `sort-lines`, `sort-fields`,
  `sort-numeric-fields`, `sort-regexp-fields`, `reverse-region`,
  `delete-duplicate-lines`), tabify.el (`tabify`, `untabify`), replace.el
  (`keep-lines`, `flush-lines`, `count-matches`), `isearch-no-upper-case-p`,
  `function-alias-p`, `add-to-ordered-list`, `degrees-to-radians` /
  `radians-to-degrees`.

### Round 32, second batch — json.c and `signal`

Regression tests: `tests/parity_json_and_signal.rs`.

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(json-parse-string "[1,")` | `(json-end-of-file 1 nil 3)` | `(args-out-of-range "[1," 3)` |
| `(json-parse-string "[1] x")` | `(json-trailing-content 1 nil 5)` | `[1]` |
| `(json-parse-string "\"\\q\"")` | `(json-escape-sequence-error 1 nil 3)` | `"q"` |
| `(json-parse-string "\"\\u00e9\\ud83d\\ude00\"")` | `"é😀"` | `"é"` (pair dropped) |
| `(json-parse-string "1e400")` | `(json-number-out-of-range-error 1 nil 5)` | `1.0e+INF` |
| `(json-parse-string "1" :object-type 'foo)` | `(error "One of hash-table, alist or plist should be specified" foo)` | `1` |
| `(json-parse-buffer)` | reads from point | void-function |
| `(json-serialize '((a . foo)))` | `(wrong-type-argument json-value-p foo)` | `"{\"a\":\"foo\"}"` |
| `(json-serialize 1.0e+INF)` | `(error "JSON does not allow Inf or NaN" 1.0e+INF)` | `"1.0e+INF"` |
| `(signal 'undefined '(1))` | `(error "Invalid error symbol" undefined)` | `(undefined 1)` |
| `(signal nil '(error "x"))` | `(error "x")` | `(nil error "x")` |
| `(signal "str" nil)` | `(wrong-type-argument symbolp "str")` | `(error)` |

- **The native JSON API is json.c's** (src/json.rs), replacing a shim over
  json.el: RFC 8259 grammar, `(SYMBOL LINE nil POSITION)` error data, surrogate
  pairs, bignum integers, `json-parse-buffer`, `json-insert`,
  `json-available-p`, and the serializer's alist/plist/hash-table rules
  (first duplicate key wins, `consp`/`symbolp`/`listp` errors in json.c's order,
  upper-case `\u00XX` escapes).
- **`signal`** follows eval.c 31.1: a nil symbol takes `(car DATA)`, the symbol
  must be a symbol with `error-conditions`, otherwise `Invalid error symbol`.
  Every condition `emacs -Q` seeds is now defined (`json-*`, `cl-no-method`,
  `domain-error`, `singularity-error`, `underflow-error`, `user-search-failed`,
  `ert-test-failed`, ...), and `cl-no-applicable-method`/`cl-no-next-method`
  inherit `cl-no-method`. Two tests that signalled an undefined `my-err`
  (`tests/eval.rs`, `tests/builtins.rs`) now `define-error` it first.
- Still open: `json-serialize` returns a multibyte string; Emacs returns a
  unibyte UTF-8 one (`"é"` prints as `"\303\251"`). elisprs strings carry no
  unibyte flag.

### Still open after round 32

- `capitalize`/`upcase` of a propertized string shares the property plist with
  the source; Emacs copies it, so `print-circle` labels differ when the plist
  is reachable from both.
- Void: `thing-at-point` and friends, `transpose-regions`,
  `encode-coding-string`/`decode-coding-string`, `get-byte`,
  `remove-list-of-text-properties`, variable watchers.
- `(match-data)` after a buffer search returns integers; Emacs returns markers.

## Round 33 — literal search case folding, the kill ring, exact timestamps, syntax-table boundaries, closure slots

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`, `lexical-binding` t). The
500-form fuzz corpus was already at the oracle-drift floor before this round —
seeds 1/7/31/101/808/909/1111/2222 reported 15/7/17/8/10/14/6/15 diverging
forms, every one of them `make-hash-table`/`split-string` 30→31 drift — so the
round came from five hand-written probe corpora of everyday forms the fuzz
grammar never generates (stdlib strings/seq/cl-lib, buffers/time/structs/EIEIO,
the kill ring, thingatpt, regexps/hash tables/numbers). Before → after, same
corpora:

| corpus | forms | before | after |
|---|---|---|---|
| p1 strings / seq / cl-lib / files / pcase | 338 | 6 | 1 |
| p2 buffers / time / structs / EIEIO / printer / reader | 182 | 36 | 15 |
| p3 kill ring / transpose / read-only (written mid-round) | 36 | 6 | 0 |
| p4 thingatpt / text-property returns (written mid-round) | 28 | 7 | 0 |
| p5 regexps / hash tables / numbers / format (written mid-round) | 165 | 6 | 3 |

The fuzz seeds are unchanged at 15/7/17/8/10/14/6/15, all drift. Regression
tests: `tests/parity_kill_ring_and_word_motion.rs`,
`tests/parity_timestamps_and_eval_progn.rs`,
`tests/parity_boundaries_closure_slots_and_docs.rs`.

| form | Emacs 31.1 | elisprs before |
|---|---|---|
| `(search-forward "hello")` over `"Hello"` | `6` | `(search-failed "hello")` |
| `(downcase-word -1)` after `HELLO` | `"hello world"` | `"HELLO world"` (`forward-word -1` did nothing) |
| `(insert "x")` with `buffer-read-only` t | `(buffer-read-only #<buffer>)` | inserted |
| `(delete-char 2)` one before ZV | `(end-of-buffer)` | deleted one |
| `(add-text-properties 0 2 '(a 2) s)` changing a value | `t` | `nil` |
| `(list s (upcase s))` under `print-circle`, S propertized | no labels | `#1=(a 1)` shared plist |
| `(kill-word 1)`, `(yank)`, `thing-at-point`, `forward-symbol`, `buffer-narrowed-p` | defined | void |
| `(time-add 0.1 0.2)` | `(10808639105689191 . 36028797018963968)` | `0.30000000000000004` |
| `(float-time '(1 2 3 4))` | `65538.00000300001` | `65538.000003` |
| `(decode-time 1.5 t t)` | `((6755399441055744 . 4503599627370496) 0 0 ...)` | `(1 0 0 ...)` |
| `(encode-time '((3 . 2) 0 0 1 1 1970 nil nil t))` | `(3 . 2)` | `(0 0)` |
| `(eval '(progn (cl-defstruct s x) (setf (s-x p) 9)) t)` | sets | `(gv-invalid-place (s-x p))` |
| `(cl-ecase 9 ((1 2) 'a) (3 'b))` | `(error "cl-ecase failed: 9, (2 1 3)")` | `(error "cl-ecase failed")` |
| `(file-relative-name "/a/b/c" "/a/d")` | `"../b/c"` | `"/a/b/c"` |
| `(string-match "\\_<foo\\_>" "a foo-bar foo")` | `10` | `2` |
| `(lambda (a) "doc" (interactive "p") a)` | `#[(a) (a) (t) nil "doc" "p"]` | `#[(a) ("doc" nil a) (t)]` |
| `(setq t 1)` | `(setting-constant t)` | compile-time `"expected a symbol"` (uncatchable) |
| `(let ((float-output-format "%.2f")) (prin1-to-string 1.2345))` | `"1.23"` | `"1.2345"` |

- **Literal searches fold case.** search.c `search_buffer_non_re` compares
  through the case canon table when `case-fold-search` is set; only the regexp
  searches did.
- **`forward-word` is syntax.c `scan_words`**: word syntax from the current
  table, negative counts, the accessible portion as the limit, `t` only when
  every word was found. casefiddle.c's word commands were already right on top
  of it once it moved backwards.
- **The kill ring** is simple.el's: `kill-new`, `kill-append`, `current-kill`,
  `kill-region` (read-only aware), `copy-region-as-kill`, `kill-ring-save`,
  `kill-line` (the real one, with its `end-of-buffer` signal and `kill-whole-line`),
  `kill-word`, `backward-kill-word`, `yank` (`insert-for-yank`,
  `yank-excluded-properties`), `push-mark`, `add-to-history`; plus
  `transpose-chars`/`-words`/`-lines` through `transpose-subr`. With no command
  loop `last-command` stays nil, so consecutive kills never append — as in
  `emacs --batch`.
- **`buffer-read-only`** is enforced at every non-empty buffer change (insdel.c
  `prepare_to_modify_buffer`), lifted by `inhibit-read-only`.
- **Copied text no longer shares plists.** intervals.c `copy_properties` copies
  each interval's plist whenever text moves into a new string or between a
  buffer and a string; every carrier here (`concat`, `substring`, the case
  functions, `insert`, `buffer-string`, `buffer-substring`) does now. This
  closes round 32's open `capitalize` plist-sharing item.
- **Timestamps are exact** (src/timefns.rs): `decode_lisp_time` to `(TICKS . HZ)`
  with bignums, `frac_to_double` rounding once, `time_arith`'s gcd/rescale and
  result-form rules, `time_cmp`'s unvalidated fast paths, `time-convert`'s
  `ticks_hz_list4`, `Fdecode_time` FORM t and `Fencode_time`'s sub-second
  seconds. time-date.el's helpers are defined.
- **`eval` of a `progn` runs each subform before expanding the next**, as
  `eval_sub` does, so a definition early in the body is visible later in it.
  (A `let` body is still compiled whole — see below.)
- **Boundaries** `\<` `\>` `\_<` `\_>` `\b` `\B` are lookarounds over the syntax
  table's word / symbol classes, and the subject's ends always count for `\b`
  (regex-emacs.c `wordbound`). `replace-regexp-in-string` is the 31.1 one
  (`match-data--translate`), and `looking-at` matches against BEGV..ZV.
- **Closure slots**: eval.c `make-interpreted-closure` puts the docstring in
  slot 4 and the interactive spec in slot 5; elisprs printed them as body forms
  and `interactive` (a macro expanding to nil) erased the spec. `aref`/`length`
  read the slots, and `documentation` / `documentation-property` /
  `function-documentation` / `defvar`'s `variable-documentation` are ported.
- Also: `float-output-format` (print.c `float_to_string`), `(setq NONSYMBOL …)`
  at run time, the bool-vector set operations and `count-consecutive`,
  `cl-copy-list` on a dotted list, `cl-no-applicable-method`'s arguments,
  files.el `file-relative-name` / `file-name-sans-versions`,
  `remove-list-of-text-properties`, `delete-and-extract-region`.

### Still open after round 33

- **EIEIO is absent**: `defclass`, `make-instance`, `oref`/`oset`,
  `slot-value`, class-dispatched `cl-defmethod` (6 p2 forms).
- A `let` (or any non-`progn`) body is compiled before it runs, so a
  `cl-defstruct`/`defmacro` inside it is not in effect for the forms after it
  in the same body; Emacs's interpreter expands lazily.
- `parse-time-string` / `date-to-time` / `days-between` (parse-time.el) are void.
- No unibyte strings: `string-as-unibyte`, `encode-coding-string`,
  `decode-coding-string`, `string-limit` with CODING-SYSTEM, `aset` of a
  non-ASCII char into a unibyte string, and `json-serialize`'s result.
- `\<` between two word characters of different scripts (`"a日"`) is a word
  start in Emacs (`word_boundary_p` via `char-script-table`); not modelled, and
  `forward-word` has the same gap.
- `define-inline` (inline.el), `?\N{NAME}` (needs the Unicode name table),
  the internal layout `make-char-table` prints, `sxhash-equal`'s actual values
  (fixed in round 35 for everything but address-hashed objects such as symbols),
  and two closures from one scope sharing their `(t)` env cons under
  `print-circle`.
- `delete-char`'s KILLFLAG is ignored; `documentation` of a primitive is nil
  (there is no etc/DOC).
- `print-gensym` + private obarrays, from round 31. (`(match-data)` markers:
  fixed in round 34.)

## Round 34 — match-data markers, `find_newline` line motion, `validate_region`, and the indent.c subrs

**Oracle: GNU Emacs 31.1.** This round finishes a buffer-motion WIP that ran
alongside rounds 31–33. Those rounds had already landed the restriction-aware
searches, `skip_chars`, `scan_words`, the read-only checks and Lisp versions
of the indentation commands; what remained, measured against 31.1 by
`tests/parity_buffer_motion_and_search.rs` (every expectation regenerated
from `emacs -Q --batch`), is below. The C sources read are `search.c`,
`cmds.c`, `editfns.c`, `buffer.c`, `indent.c` and `syntax.c`.

### R34-A. ✅ FIXED — `match-data` after a buffer search answered integers

`Fmatch_data` answers MARKERS into the searched buffer when the last match was
a buffer search, and with INTEGERS non-nil APPENDS that buffer. REUSE and
RESEAT were ignored. `set-match-data` accepted only integers, so restoring a
marker list lost the match; it now takes markers, a trailing buffer and
RESEAT, and a nil start skips its end as `Fset_match_data` does.
`save-match-data` passes RESEAT `t`, as subr.el's does.

```text
(with-temp-buffer (insert "foo bar") (goto-char 1) (re-search-forward "fo")
  (let (r) (save-match-data (re-search-forward "bar") (push (match-beginning 0) r))
       (push (match-data) r) r))
emacs:   ((#<marker in no buffer> #<marker in no buffer>) 5)
before:  ((1 3) 5)
```

### R34-B. ✅ FIXED — line positions were not `bol` / `eol`

`pos-bol`, `pos-eol`, `line-beginning-position`, `line-end-position`,
`beginning-of-line`, `end-of-line` and `forward-line` are ports of
`find_newline`, `scan_newline_from_point`, `bol`, `eol` and `Fforward_line`.
A count of 0 or less scans back `1 - N` newlines, and a bignum N is clipped
the way `bol`/`eol` clip it rather than rejected.

```text
(with-temp-buffer (insert "a\nb") (goto-char 1)
  (list (pos-bol 2) (pos-eol 2) (line-end-position 0) (line-beginning-position 0)
        (line-end-position -1) (pos-bol 5) (pos-eol 5)))
emacs:   (3 4 1 1 1 4 4)
before:  (3 4 2 1 2 4 4)
```

### R34-C. ✅ FIXED — region and BOUND arguments

`delete-region`, `delete-and-extract-region` and `insert-buffer-substring` go
through `validate_region` / `fix_position`, so an out-of-range bignum is
`(args-out-of-range BUFFER START END)` rather than `integer-or-marker-p`. The
search commands check BOUND against the direction `search_command` computes
before COUNT 0 returns point: `(search-forward "c" 5 t 0)` from 1 signals
`Invalid search bound (wrong side of point)` (a COUNT of 0 searches
backward for the check) where elisprs answered 1. A literal search is the
`regexp-quote`d regexp search, sharing its case folding and its restriction.

### R34-D. ✅ FIXED — columns

`current-column` counted every character as one column with a fixed tab width
of 8; it is `scan_for_column` with `tab-width` (`SANE_TAB_WIDTH`) and
`char-width`, so `中文a` ends at column 5.

### R34-E. ✅ FIXED — indent.c and editfns.c functions are subrs

`current-indentation`, `indent-to`, `move-to-column` (indent.c),
`insert-buffer-substring`, `point-min-marker`, `point-max-marker` and
`delete-and-extract-region` (editfns.c) were prelude defuns, so `subrp` was nil
and their argument checks were Lisp's. They are ports of the C functions;
the prelude definitions are gone. `backward-word` negates through `-`, so a
non-number ARG is `number-or-marker-p`, as simple.el's.

### R34-F. ✅ FIXED — `random` was not `Frandom`

A non-positive LIMIT signalled `(args-out-of-range "random limit must be
positive")`; Emacs's data is `(args-out-of-range LIMIT)`. A bignum LIMIT, a
float, a symbol or a string was `(wrong-type-argument integerp X)`; `Frandom`
bounds by a positive bignum, reseeds from a string's contents, and otherwise
answers a random fixnum over the whole fixnum range (negative ones included).

### R34-G. ✅ FIXED — `read` accepted only a string

`(read BUFFER)` reads from that buffer's point (current or not) to its `ZV`
and leaves point after the object; `(read MARKER)` reads from the marker and
advances it; running out of text leaves point at `ZV`. `read`'s STREAM is now
optional as in `Fread`. Still open: a function STREAM, and STREAM nil / t
(`standard-input`, the minibuffer in batch).

### R34-H. ✅ FIXED — `format-time-string`'s `%z` family

`%:z`, `%::z` and `%:::z` printed literally. They and `%z` are now
nstrftime's `do_z_conversion` / `do_tz_offset`: the sign always prints, the
digits are zero-padded to the conversion's width or a field width, `-` drops
the padding and `_` pads with spaces before the sign; `%::::z` and a colon
before anything but `z` are copied through.

```text
(format-time-string "%:z|%:::z|%-:z|%_z" 0 3600)
emacs:   "+01:00|+01|+1:00| +100"
before:  "%:z|%:::z|%:z|+0100"
```

### R34-I. ✅ FIXED — string escapes under `prin1`

`print-escape-multibyte` was ignored; print.c writes each non-ASCII character
as `\xXXXX` and puts `\ ` before a following hex digit. Under
`print-escape-control-characters`, `octalout` widens an escape to three digits
when the next character is an octal digit: `(string 1 ?5)` prints `"\0015"`,
which elisprs printed as `"\15"` (a different string when read back).

### R34-J. ✅ FIXED — every run wrote two lines to stderr

`command-line-args` and `command-line-args-left` were `defvar`ed with a
docstring before the prelude defines `put`, so recording
`variable-documentation` failed and every `elisp` invocation printed
`elisprs: prelude form failed: void-function: put` twice. They are now defined
after `put`.

### R34-K. ✅ FIXED — buffer modification state was void

`buffer-modified-p`, `set-buffer-modified-p`, `restore-buffer-modified-p`,
`buffer-modified-tick`, `buffer-chars-modified-tick` and
`with-silent-modifications` were void. Each buffer now carries `MODIFF`,
`CHARS_MODIFF`, `SAVE_MODIFF` and `AUTOSAVE_MODIFF`: a text change of N
characters advances `MODIFF` by `modiff_incr` (`floor(log2 N) + 1`) and sets
`CHARS_MODIFF` to it, a text-property change that changes something advances
`MODIFF` by one, and `buffer-modified-p` answers `autosaved` after
`(restore-buffer-modified-p 'autosaved)`. `set-text-properties` follows
`validate_interval_range`: nil on an empty range, and nil without a change on
a buffer that has no interval tree — one that outlives its properties until
all of the buffer's text is deleted.

```text
(with-temp-buffer (insert "abcd") (erase-buffer) (insert (make-string 1000 ?a))
  (buffer-modified-tick))
emacs:   17          ; 1 + 3 + 3 + 10
before:  (void-function buffer-modified-tick)
```

### R34-L. ✅ FIXED — region case commands collapsed markers

`upcase-region`, `downcase-region`, `capitalize-region` and
`subst-char-in-region` deleted the region and inserted the converted text, so
a marker inside it collapsed to its start and point moved. They now overwrite
the text in place (`casify_region`, `Fsubst_char_in_region`), keeping markers,
point and text properties, and count one change of the region (from the first
replaced character, for `subst-char-in-region`, which changes nothing when
FROMCHAR does not occur). A case conversion that changes the length (`ß`)
still deletes and re-inserts.

### R34-M. ✅ FIXED — `position-bytes` and `byte-to-position` were void

Both are editfns.c's: they work on the whole buffer regardless of the
restriction, answer nil outside it, and `byte-to-position` of a byte inside a
multibyte character is that character's position.

### R34-N. ✅ FIXED — two `format` corners

`(format "%3%")` signalled `Not enough arguments`; `styled_format` copies a
`%` for a `%` conversion whatever flags or width precede it, without consuming
an argument. A field number now repositions the argument counter, so
`(format "%2$s %s" 1 2 3)` is `"2 3"` (it was `"2 1"`). The `#` flag always
leaves a decimal point: `(format "%#.0f" 1.0)` is `"1."` and `(format "%#g"
100000.0)` is `"100000."`.

### R34-O. ✅ FIXED — `\?` in replacement text

`Freplace_match` keeps `\?` in a string replacement (`"a\?c"`) and signals
`Invalid use of ‘\’ in replacement text` in a buffer one; elisprs turned it
into `?` in both.

### Still open after round 34

- **A bounded regexp search whose leftmost match crosses BOUND.** Emacs stops
  the matcher at BOUND while its assertions still see the text beyond it;
  fancy-regex has no stop position, so elisprs matches against the text cut at
  BOUND, where an end assertion at BOUND is true that Emacs evaluates as false.
- **`match-string` without STRING after a `string-match`** reads the matched
  string; Emacs's reads the CURRENT BUFFER. The prelude's `format-spec` relies
  on the elisprs behaviour.
- `word_boundary_p`'s script split (`abcαβγ` is two words in Emacs) needs
  `char-script-table`.
- A string keeps its interval tree after `remove-text-properties` strips its
  last property, so a later `(set-text-properties 0 2 nil S)` answers t in
  Emacs; elisprs answers nil there (buffers are modelled, strings are not).
- `string-collate-lessp` with IGNORE-CASE (`"a"` vs `"B"`) and `sxhash-eq`
  values differ; both depend on the C library and the object layout.
- `\cg` and the other category escapes are unsupported in regexps.

## Round 35 — `cl-typep`, `seq-let`/`pcase-setq`, macro arity, lambda lists, `commandp`

**Oracle: GNU Emacs 31.1.** Found by probing areas the fuzzer's generator does
not reach; every expectation in
`tests/parity_types_lambda_lists_and_commands.rs` is `emacs -Q --batch` output.
Sources read: `cl-macs.el`, `cl-preloaded.el`, `cl-extra.el`, `seq.el`,
`pcase.el`, `eval.c` and `data.c` (31.1).

### R35-A. ✅ FIXED — `cl-typep` was not cl-macs.el's

The prelude's `cl-typep` mangled every unknown atom into `TYPEp`, so `real`,
`base-char` and `extended-char` were `void-function realp` (and so was
`(cl-typecase x (real ...))`); bounds applied to `(fixnum ...)`,
`(signed-byte ...)` and `(real ...)` heads Emacs rejects; `(integer (5) *)`
signalled `number-or-marker-p`; `(foo)` answered nil. It is now the function
body of the `define-inline`: `cl-deftype-satisfies` first, then a
`cl-deftype-handler`, the `(integer|float|number MIN MAX)` bounds (MIN and MAX
are the first two arguments, as the compiled `(or `(,min ,max)
pcase--dontcare)` leaves them), `not`/`and`/`or`/`eql`/`member`/`satisfies`,
`TYPEp`/`TYPE-p`/`TYPE`, and `Unknown type` / `Bad type spec`.
`cl-defstruct` registers its predicate as `cl-deftype-satisfies`.

```text
(list (cl-typep 1.0 'real) (cl-typep 0 '(integer 1)) (cl-typep 5 '(integer 0 10 20)))
emacs:   (t nil t)
before:  (void-function realp)
```

### R35-B. ✅ FIXED — `cl-deftype` and the derived types

`cl-deftype` only stored a handler. It is cl-macs.el's: the expander defaults
omitted `&optional`/`&key` arguments to `*`, a call with no arguments computes
the atomic predicate (`(satisfies F)` is F itself, a required argument means
none), `(declare (parents ...))` is consumed, and `cl--define-derived-type`
records both properties. `natnum`, `keyword`, `command`, `character`,
`base-char`, `extended-char` and `real` are defined as in cl-preloaded.el /
cl-macs.el. Not modelled: the derived-type class object `cl-defmethod` would
dispatch on.

### R35-C. ✅ FIXED — `cl-coerce`

`(cl-coerce "a" 'character)` answered `"a"` and any unknown TYPE returned the
object. It is cl-extra.el's: identity when the object already has the type
(`eq`), `bool-vector`, characters from one-character strings and symbols,
`(cl-typep x type)`, else `Can't coerce`.

### R35-D. ✅ FIXED — `seq-let`, `seq-setq` and the `seq` pattern

`seq-let` bound with `elt`, so a nested argument list was `binding name must
be a symbol` and `seq-setq` answered the last element. Both are now seq.el's
`pcase-let` / `pcase-setq` over `seq--make-pcase-patterns`, and the `seq`
pcase pattern is `(and (pred seqp) (app (seq--elt-safe _ I) P)...)`, which
gives it `&rest`. pcase's `app` follows `pcase--funcall`: `_` in a call form
stands for the value, and `(not F)` negates.

```text
(let (a b c) (list (seq-setq (a (b c)) '(1 (2 3))) a b c))
emacs:   (1 1 2 3)
before:  (wrong-type-argument symbolp (b c))
```

### R35-E. ✅ FIXED — `pcase-setq`

pcase.el's: `(pcase-setq PAT VAL)` with a trivial pattern is `(setq PAT VAL)`,
further pairs become a `progn` of single `pcase-setq`s, an odd count of extra
arguments is `(wrong-number-of-arguments pcase-setq N)`, and the value is the
last assignment. `(pcase-setq a)` is now the macro's own arity error.

### R35-F. ✅ FIXED — macro arity errors

A macro called with the wrong number of arguments signalled
`(error "wrong-number-of-arguments")`. `funcall_lambda` names the expander:
`(wrong-number-of-arguments #[(a b) (a) (t)] 1)` for a user `defmacro`, and
the byte-code template `(MANDATORY . NONREST)` for the preloaded macros
(`(macroexpand '(push 1))` is `(2 . 2) 1`). The host records where the
prelude's objects end (also on a cache hit) to tell the two apart.

### R35-G. ✅ FIXED — `(lambda ...)` lists are functions

`(funcall '(lambda (x) x) 4)`, `apply` and `mapcar` of a quoted lambda, and a
function cell holding a lambda list signalled `invalid-function`. eval.c's
`funcall_general` calls such a list with an empty lexical environment, i.e.
under dynamic binding; arity errors name the list and `(lambda)` is
`invalid-function`. `functionp` is `FUNCTIONP` (a lambda list is a function;
an autoload is one unless its TYPE is non-nil) and `func-arity` handles lambda
lists through `lambda_arity`.

### R35-H. ✅ FIXED — `commandp` and `interactive-form`

`commandp` was a stub answering nil and `interactive-form` was void. They are
eval.c's `Fcommandp` and data.c's `Finteractive_form` for closures (the
interactive slot), lambda lists (`(interactive ...)` in the body), strings and
vectors (keyboard macros), autoloads (the INTERACTIVE element) and the
`interactive-form` symbol property. `closurep` is nil for a macro, whose cell
is a cons in Emacs.

### R35-I. ✅ FIXED — `sxhash-equal` / `sxhash-eql` / `sxhash-eq` values

The hashes were an elisprs-local FNV mix: `(sxhash-equal 1)` was
`980419151183746833` where Emacs answers 1. They are now fns.c's `sxhash_obj`
on a 64-bit build — fixnums by their 62-bit value, floats by their bits,
bignums by sign and limbs, strings by `hash_char_array` over their UTF-8
bytes, lists and vectors combined to depth 3 and length 7, bool-vectors by
words — reduced by `reduce_emacs_uint_to_fixnum`, which can give a negative
fixnum. A fixnum's `sxhash-eq`/`sxhash-eql` is `XHASH ^ XTYPE`. Symbols and
other objects Emacs hashes by address keep a stand-in in the address range.
Tracked by `tests/parity_sxhash_quoting_and_supplied_p.rs`.

```text
(list (sxhash-equal "abc") (sxhash-equal -1) (sxhash-eql 1.5))
emacs:   (8059383 -1152921504606846976 -1151232654746583040)
before:  (302266944369876780 2305843009213693951 2303591209400008704)
```

### R35-J. ✅ FIXED — `text-quoting-style`

The variable did not exist and `(text-quoting-style)` always answered `curve`,
so `(let ((text-quoting-style 'grave)) (format-message "`x'"))` curved the
quotes. doc.c's `Ftext_quoting_style` now reads it (`grave`, `straight`, else
`curve`), and `format-message`, `error`/`user-error`/`message` and
`substitute-command-keys` follow it as `styled_format` and help.el do.
help.el's `substitute-quotes` and minibuffer.el's `format-prompt` (with
`minibuffer-default-prompt-format`) were void and are defined.

### R35-K. ✅ FIXED — supplied-p variables in cl lambda lists

`(VAR DEFAULT SVAR)` after `&optional` or `&key` left SVAR unbound
(`void-variable`), in `cl-destructuring-bind`, `cl-defun` and `cl-defmacro`.
SVAR is now t exactly when the argument was supplied, and a
`((KEYWORD VAR) DEFAULT SVAR)` key spec names its keyword.

### R35-L. ✅ FIXED — `pcase-let` bound sequentially

`pcase-let` was `pcase-let*`, so `(let ((a 1)) (pcase-let ((a 2) (b a)) b))`
answered 2. It is pcase.el's: every EXP is evaluated first (into a
temporary unless its pattern is a plain variable), then `pcase-let*`
destructures them.

### R35-M. ✅ FIXED — `lambda` was not a macro, and `cond` conditions were not expanded

`(macroexpand '(lambda (x) x))` answered the form itself and `(fboundp
'lambda)` was nil; subr.el defines `lambda` as a macro expanding to
`#'(lambda ...)`. The compiler still lowers `lambda` directly, and
`macroexpand`, `macroexpand-1` and the function cell now see the macro, as for
`when`/`unless`. `macroexpand-all` walked a `cond` clause as a call, so a
`(lambda ...)` condition kept its bare head; macroexp.el's
`macroexp--all-clauses` expands every element of every clause. Tracked by
`tests/parity_lambda_macro_and_cond_clauses.rs`.

### Still open after round 35

- Subrs carry no interactive spec, so `(commandp 'forward-char)` is nil
  (Emacs: t); `interactive-form` of an autoload does not load it; the OClosure
  `oclosure-interactive-form` delegation is not modelled.
- A macro's function cell is a closure object, not the cons `(macro . FN)`:
  `(car-safe (symbol-function 'push))` is nil where Emacs answers `macro`.
- `(when)` / `(unless)` with no arguments are compiler intrinsics and answer nil;
  Emacs signals `(wrong-number-of-arguments (1 . 1) 0)`.
- elisprs expands a top-level form completely before running it, so a macro
  error inside `condition-case` escapes it; Emacs falls back to lazy expansion
  after an eager-expansion failure and the handler catches it.
- `(cl-typep 5 '(real 1 (6)))` signals `Bad type spec: (satisfies . FN)` on
  both, but FN prints as an interpreted closure here and as byte code in Emacs.
- No unibyte strings: `string-limit` with a CODING-SYSTEM, `"\M-a"` in a string
  literal (Emacs: unibyte `"\341"`) and `encode-coding-string` need them.
  ✅ FIXED in round 57.
- `?\N{NAME}` needs the Unicode name table; only `U+XXXX` names read.
- `(defvar X)` without a value marks X special globally; Emacs makes it special
  only for the enclosing scope, so `special-variable-p` answers nil there.
- pcase's `(rx ... (let VAR RX))` binding is not supported.

## Round 36 — lazy `eval` expansion, cconv closure sources, file-error data, per-buffer variables

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`; the fuzzer with
`EMACS_VERSION_EXPECT=31.1`). Every expectation below is in a `tests/parity_*`
file named with the fix.

### R36-A. ✅ FIXED — `(when)` / `(unless)` with no COND

Closes the round-35 open item. Both are `(cond &rest body)` macros in subr.el,
so a missing COND is `(wrong-number-of-arguments (1 . 1) 0)` from the
expander — signalled when the form runs (or is expanded by `macroexpand*`),
never when the enclosing code is compiled. `tests/parity_macroexpand_intrinsics.rs`.

### R36-B. ✅ FIXED — hash table weakness and user test names

`:weakness t` is stored as `key-and-value`; a non-nil weakness prints
(`#s(hash-table weakness key)`) and the `#s(hash-table …)` reader takes it
(validating it like `make-hash-table`); a `define-hash-table-test` table
prints `test NAME`; `copy-hash-table` keeps the user test and the free list.
`tests/parity_hash_table_weakness_and_user_tests.rs`.

### R36-C. ✅ FIXED — `eval` expands a macro call only when it is reached

Closes the round-35 item "a macro error inside `condition-case` escapes it"
for the `eval` path (which is what the fuzzer drives). eval.c `eval_sub`
expands at the call, so `(eval '(if nil (BROKEN) 'ok))` is `ok`, and a
`condition-case`/`catch` inside the form receives the expander's error or
throw. The `eval` walk now replaces a failing expansion with a form that
replays it (`(signal 'SYM 'DATA)` / `(throw 'TAG 'VAL)`).
`tests/parity_lazy_eval_expansion.rs`.

### R36-D. ✅ FIXED — `max` / `min` are `minmax_driver`

A marker answers as its position (Emacs returned `3`, elisprs the marker), and
a NaN after the first argument is returned before the rest are type-checked:
`(max 1 0.0e+NaN "x")` is NaN. `tests/parity_minmax_driver.rs`.

### R36-E. ✅ FIXED — file errors carry `report_file_errno` data

`(file-missing "Opening input file: No such file: x")` (and plain `file-error`
for most operations) is now fileio.c's shape:
`(file-missing "Opening input file" "No such file or directory" "/abs/x")`,
with `permission-denied` for EACCES and `file-already-exists` (no operation
string) for EEXIST. File names are expanded against `default-directory`
before the subr runs, as each C function does; `default-directory` starts
from `$PWD` when it names `.` (sysdep.c); `delete-file` of a missing file is
not an error; `copy-file` refuses an existing NEWNAME first;
`make-directory` is files.el's over a new `make-directory-internal`; and
`signal` takes a whole error object when DATA is omitted (Emacs 31).
`tests/parity_file_error_data.rs`.

### R36-F. ✅ FIXED — closures print `when` / `unless` unfolded

The load walk is `macroexpand-all`, which unfolds them, so
`(let ((y 1)) (lambda (x) (when x y)))` prints `#[(x) ((if x (progn y))) ((y . 1))]`.
`tests/parity_closure_capture_pruning.rs`.

### R36-G. ✅ FIXED — a closure made under `eval` prints the source cconv leaves

`Ffunction` hands `cconv-make-interpreted-closure` the body as written: kept
when no lexical variable is in scope (`#[nil ((push 1 z)) (t)]`), otherwise
replaced by its `macroexpand-all`, with captures recomputed from the expansion
and an expander error signalled at creation.
`tests/parity_lazy_eval_expansion.rs`.

### R36-H. ✅ FIXED — `let` over an automatically buffer-local variable

With no local in the current buffer, `let` binds the DEFAULT
(SPECPDL_LET_DEFAULT), so a buffer made inside the `let` sees the value, and a
`setq` in the same buffer while it is live sets the default
(`let_shadows_buffer_binding_p`). elisprs always made a local.
`tests/parity_buffer_local_let.rs`.

### R36-I. ✅ FIXED — buffer.c's per-buffer variables

`fill-column`, `left-margin`, `buffer-file-name`, `word-wrap` and the rest of
`DEFVAR_PER_BUFFER` were void, and `case-fold-search`/`tab-width` were plain
globals, so `(with-temp-buffer (setq case-fold-search nil))` leaked into
every buffer. They are bound with the measured defaults and automatically
buffer-local. `tests/parity_buffer_local_let.rs`.

### Still open after round 36

- Version drift, not elisprs bugs against 30.2, but divergences against the
  31.1 oracle the fuzzer now runs with: `make-hash-table` argument errors
  (`Odd number of arguments` / `Invalid keyword argument`), `split-string`'s
  `sequencep`, and cl-seq.el's `*-if` functions, which 31.1 routes through
  `:test #'funcall` so a nil PRED is `(void-function nil)`. Retargeting the
  tree to 31.1 is a decision, not a fix.
- `handler-bind` (Emacs 30) is not implemented; its handlers run at signal
  time, before unwinding, which the error-propagation model has no hook for.
- "Always local" per-buffer variables (`buffer-file-name`, `major-mode`,
  `default-directory`, …) are not `local-variable-p` in a fresh buffer, and a
  new buffer does not inherit the creating buffer's `default-directory`.
- `lisp-indent-function` / `doc-string-elt` properties from `declare` are not
  recorded (`(get 'when 'lisp-indent-function)` is nil, Emacs 1).
- `fill-region` and the rest of fill.el are void.
- Loading a file does not wrap an eager-expansion failure as
  `(error "Eager macro-expansion failure: …")`.


## Round 37 — always-local slots, `declare` properties, primitive commands, scope-local `defvar`, eager load expansion, reader

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`; the fuzzer with
`EMACS_VERSION_EXPECT=31.1`). Every expectation below is in a `tests/` file
named with the fix.

### R37-A. ✅ FIXED — buffer.c's always-local slots

Closes the round-36 item. The slots `init_buffer_once` flags -1
(`buffer-file-name`, `major-mode`, `mode-name`, `default-directory`,
`buffer-read-only`, `buffer-undo-list`, …) are local in every buffer from birth;
a new buffer starts from `reset_buffer`'s constants, inherits the creating
buffer's `default-directory`, and has `buffer-undo-list` t when its name starts
with a space; `kill-local-variable` keeps them; `kill-all-local-variables`
resets `major-mode`/`mode-name`/`buffer-invisibility-spec`; `(default-value
'default-directory)` is nil. `tests/parity_buffer_local_let.rs`.

### R37-B. ✅ FIXED — `local-variable-p` BUFFER

It always asked about the current buffer; it now decodes BUFFER (before
checking VARIABLE, `(wrong-type-argument bufferp 4)`), and
`local-variable-if-set-p` follows `Flocal_variable_if_set_p`.
`tests/parity_buffer_local_let.rs`.

### R37-C. ✅ FIXED — `declare` properties of the preloaded definitions

Closes the round-36 item: `(get 'when 'lisp-indent-function)` is 1. A
`declare` in a prelude definition made before the declaration bridge was
dropped; those are now recorded and replayed (and stripped from the body, as
byte-run.el does), the subr.el/byte-run.el/custom.el/keymap.el `declare`s the
ports lacked are added, and lisp-mode.el's `put` block is ported.
Definitions Emacs only autoloads (`cl-defun`, `define-minor-mode`, …) carry
their full `declare` here, matching Emacs after the library is loaded.
`tests/parity_declare_properties.rs`.

### R37-D. ✅ FIXED — primitives that are commands

`commandp` and `interactive-form` read a primitive's `DEFUN` intspec:
`(commandp 'forward-char)` is t, `(interactive-form 'goto-char)` is the spec
form. The case/syntax commands elisprs defines in Lisp gained their
`interactive` specs. `tests/parity_types_lambda_lists_and_commands.rs`.

### R37-E. ✅ FIXED — a value-less `(defvar SYM)` is scope-local

Closes the round-36 target. Under lexical binding `Fdefvar` conses the bare
SYM onto the environment: SYM is dynamically bound by the `let`s of the rest
of that scope only (to the end of the file at top level), and
`special-variable-p` stays nil. The environment carries the declaration, so a
closure keeps it when its body `let`-binds SYM (`((y . 2) ww)`), and an
environment of declarations only is kept whole (`(xx t)`). `eval`'s `progn`
subforms now share one environment. `internal--define-uninitialized-variable`
still sets `declared_special` for good. The shard format is 14 (a closure's
environment entry may be a declaration). `tests/parity_local_defvar.rs`.

### R37-F. ✅ FIXED — eager macro-expansion on `load`

Closes the round-36 item. A loaded file's top-level forms are
`macroexpand-all`ed whole before they run, and an expander's error is
`(error "Eager macro-expansion failure: %S" ERR)`, outside any
`condition-case` in the form. `elisp -e` keeps `--eval`'s lazy expansion.
`tests/parity_eager_load_expansion.rs`.

### R37-G. ✅ FIXED — reader

`(read STRING)` read every object in the string and signalled on trailing
text (`(read "a)")`); it reads one. A character literal must be followed by a
delimiter: `?ab` is `(invalid-read-syntax "?")`.
`tests/parity_read_streams_random_and_print_escapes.rs`, `tests/reader.rs`.

### Still open after round 37

- Version drift (unchanged): `make-hash-table` argument errors,
  `split-string`'s `sequencep`, cl-seq.el's `*-if` with a nil PRED, and the
  `end-of-file` data of a `read` inside a loaded file.
- `documentation` of a primitive is nil: its docstring lives in Emacs's
  `etc/DOC`, which elisprs neither ships nor reads. Embedding Emacs's
  docstrings, or reading an installed Emacs's DOC file, is a decision.
- Unibyte strings (`unibyte-string`, `"\x80"`, `string-as-unibyte`,
  `encode-coding-string`, `byte-to-string`). ✅ FIXED in round 57.
- Void: `transpose-regions`, `indent-rigidly`, `substitute-in-file-name`,
  `text-mode`, `emacs-lisp-mode`, `get-char-code-property`, `?\N{NAME}`.
- Reader: `#[...]` as an interpreted-function literal (`#_SYMBOL` is read now).
- A char-table prints its ranges, not Emacs's `#^[...]` slot layout.
- A closure pruned to only `let`-bound declarations prints `(ww t)` where
  cconv gives `(ww)`; `(let () (defvar x))` ends the declaration with the
  `let`, where Emacs's `Flet` leaves the environment unbound.
- `handler-bind`, fill.el — design decisions, not attempted.

## Round 38 — cl-lib ported from source, `split-string`, `sort` argument lists, void heads

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`; the fuzzer with
`EMACS_VERSION_EXPECT=31.1`). New corpus families in `scripts/fuzz/gen.el`
(`cl-loop` clause combinations, cl-seq keyword lists, `sort` argument lists, a
void head with a side-effecting argument) found the items below. Expectations
are in `tests/parity_cl_lib_31.rs`, `tests/parity_split_string_31.rs` and the
files named in each entry
(`tests/parity_time_zones.rs` for R38-G).

### R38-A. ✅ FIXED — `cl-loop` is cl-macs.el's, not a subset

The prelude carried a hand-written `cl-loop` for "the common clauses". It
diverged wherever clauses combine: `for i … and j = 0 then i` stepped `j` from the
already-advanced `i`, `into` was unsupported outside accumulators, and a damaged
clause reported a message of its own instead of `Expected a cl-loop keyword,
found X` / `Malformed ‘cl-loop’ macro`. The clause parser, `cl--loop-let`,
`cl--loop-handle-accum` and `cl--loop-build-ands` are now cl-macs.el's text
(31.1), with cl-extra.el's `cl--map-intervals` / `cl--map-overlays`.

### R38-B. ✅ FIXED — cl-seq.el is 31.1's

31.1 rewrote cl-seq around `cl--parsing-keywords` and `:test #'funcall`, so the
`*-if` functions call their predicate (`(cl-position-if nil '(1 nil 2))` is
`(void-function nil)`; 30 matched the nil elements), `:test nil` / `:key nil`
mean "not supplied", `:from-end` with `:count` removes from the right, and
`cl-endp` is `(cl-check-type x list)`. The hand-written versions are replaced by
the file itself, plus `cl--compiler-macro-member` / `-assoc`, `cl-case` /
`cl-ecase` / `cl-typecase` / `cl-etypecase` (`Misplaced t or ‘otherwise’
clause`, `Duplicate key in case`), `cl-list-length` and `cl-parse-integer`
(`:start`, `:end`, `:junk-allowed`, `Not an integer string`).

`macroexp-let2` ends with `eql` where macroexp.el has `eq`: a float has no
object identity here (R23-F), and a copyable float constant would otherwise be
bound as a variable named `1.5`.

### R38-C. ✅ FIXED — `split-string` is 31.1's subr.el

The 30.x `push-one` walk is replaced by the 31.1 index walk, through the real
`string-match` / `substring` builtins: an empty-matching separator splits between
every character and keeps both end items, TRIM is built with `concat` (any
sequence, `sequencep` for the rest), the length of STRING is taken first, the
match data is the last search's, and `split-string-default-separators` is read at
call time. This is the "Oracle drift" item below, now followed.

### R38-D. ✅ FIXED — `sort`'s argument list is `Fsort`'s

Two arguments are the old `(sort SEQ PRED)`; any other even count is
`(error "Invalid argument list")`; keyword pairs reject an unknown keyword with
`(error "Invalid keyword argument" KW)` (`:predicate` was accepted); all of it is
decided before SEQ is inspected; `:reverse` sorts the reversed input so equal
elements keep their order.

### R38-E. ✅ FIXED — a void head is signalled before its arguments

`eval_sub` signals `(void-function F)` before any argument form runs, for an
unbound symbol, `nil`, `t`, and an alias chain that dead-ends (the datum is the
symbol as written). elisprs evaluated the arguments first, so
`(foo (setq x 9))` left `x` at 9. The `CHECK_ARITY` guard now covers a head with
no function cell (excluding the intrinsic names `call_function` answers itself
and `rust { }` FFI exports); the cache format version is bumped because a v14
chunk has no guard on `nil`/`t` heads.

### R38-F. ✅ FIXED — prelude closures report the arity template

Preloaded and autoloaded Lisp is byte-compiled in Emacs, so a wrong-arity call
signals `(wrong-number-of-arguments (MANDATORY . NONREST) N)`; the prelude's
Lisp definitions printed their own closure (`(cl-union 1)` printed its whole
closure `#[(list1 list2 &rest cl-keys) …]`). A closure the prelude created now reports
the template, except for the names that are C subrs in Emacs
(`PRELUDE_C_SUBR_NAMES`), which name the callee as written. A program's own
closures still name themselves, as they do in Emacs.

### R38-G. ✅ FIXED — time zones

`format-time-string`, `current-time-string`, `decode-time` and `encode-time`
treated every ZONE but nil, `wall` and an integer as UTC. An integer is now
named `+HH[MM[SS]]` (`%Z`), an `(OFFSET ABBR)` list carries OFFSET and ABBR
(`(wrong-type-argument stringp ABBR)` for a non-string; a third element is
ignored), a string is a TZ string resolved by libc (`"America/New_York"`,
`"JST-9"`, `"<+03>-3"`), and an offset of 168 hours or more falls back to UTC.
`tests/parity_time_zones.rs` needs the system tz database for the Olson names.

### Not fixed

- **`make-hash-table` keyword list order.** 31.1 scans the pairs from the end,
  so the LAST unknown keyword is the one named (`(make-hash-table 'eq 'eq :bogus
  0)` names `:bogus`, `(make-hash-table 'test 'eq 'size 3)` names `size`), and a
  non-symbol `:test` is `(wrong-type-argument symbolp V)` rather than `(error
  "Invalid hash table test" V)`. The function is being rewritten in the working
  tree by another change that is not committed; this item is left to it.
- **`eq` on a float.** `(let ((x 1.5)) (eq x x))` is `t` in Emacs and `nil` here
  (R23-F). Needs boxed floats and a collector.
- **`being the key-codes` / `key-bindings` / `key-seqs`** in `cl-loop` need
  `map-keymap`, and keymaps are not implemented.
- **`parse-time-string`, `iso8601-parse`, `date-to-time`, `make-decoded-time`,
  `decoded-time-add`, `char-fold-to-regexp`** are void.
- **`string-collate-equalp` with IGNORE-CASE** answers `t`; 31.1 on this
  platform answers `nil` for `("a" "A" nil t)`.
- **Eager expansion in `eval_str` / `-e`.** A macro-expansion error inside a
  `condition-case` is not caught when the form is run through `-e` (a `load`
  walk, which is also what `emacs -l` does); `eval` is lazy and agrees.

## Round 39 — verbatim libraries on demand, `nstrftime`, time range, keymap traversal, `make-hash-table`

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch`; run the fuzzer with
`EMACS_VERSION_EXPECT=31.1`). Found by differential probes written per area
(time formatting, keymaps and events, `map.el`, text properties, printing) and
run against the oracle in fresh processes. Expectations are in
`tests/parity_time_ranges_and_strftime.rs`, `tests/parity_bundled_libraries.rs`,
`tests/parity_keymap_events_31.rs`, `tests/parity_map_generic_31.rs` and
`tests/parity_fuzz_findings.rs`.

### R39-A. ✅ FIXED — libraries Emacs loads on demand are bundled, verbatim

`parse-time-string`, `iso8601-parse` & co., `thunk`, and `char-fold-to-regexp`
did not exist. They are now the Emacs 31.1 files (`src/lisp/`, listed in
`src/bundled.rs`), reached the way Emacs reaches them: `load` / `require` fall
back to the bundled table after `load-path`, and `(autoload SYM FILE)` objects
load their file when the symbol is called (`autoload-do-load`; the call path
used to signal `invalid-function` on any autoload object). Only the
`;;;###autoload` functions are bound at startup (`parse-time-string`,
`char-fold-to-regexp`); `iso8601-parse` is void until `(require 'iso8601)`, as
in a stock `emacs -Q`. `time-date.el` is preloaded verbatim, which also brought
`decoded-time-add`, `make-decoded-time`, `decoded-time-set-defaults`,
`decoded-time-period`, `date-to-day`, `days-between`, `seconds-to-string` and
`safe-date-to-time`, and replaced a condensed `format-seconds` whose rounding
differed (`(format-seconds "%s" 1.5)` is `"1"`).

`char-fold` is the one modified file: `char-fold--make-table` derives its table
from the Unicode decomposition database, which elisprs does not carry, so the
table Emacs 31.1 builds is bundled as data (`src/lisp/char-fold-data.el`) and
`char-fold-table` is initialised from it.

### R39-B. ✅ FIXED — `format-time-string` is gnulib's `nstrftime`

The hand-written directive loop gave way to a port of `strftime.c` (`src/strftime.rs`):
flags `_-+0^#`, widths, the `E`/`O` modifiers, `%q`, `%F` with a signed year
past 9999, `%N` width and trailing-zero rules, and bad-format recovery
(`%5%` is `"   %5%"`: the first `%5` is copied with padding, the lone `%` that
follows is its own conversion). Year-like fields count the sign toward the
width: `%Y` of year -1 is `-001`, `%C` is `-0`, `%y` is `01`, `%G` follows the
ISO year. `%a %A %b %B %h %c %x %X %p` come from libc's `strftime` under the
environment's `LC_TIME`, as in an Emacs without `_NL_CURRENT`.

### R39-C. ✅ FIXED — time values outside 1900–2038 and past `tm_year`

`encode-time` answered `(-1 65535)` for every date before 1900 on macOS
(`mktime`/`timegm` refuse them), and `decode-time` / `format-time-string`
wrapped on a year past `tm_year` instead of signalling
`(error "Specified time is not representable")`. UTC and fixed-offset zones are
now proleptic Gregorian arithmetic on `i64`; a named zone falls back to
inverting `localtime_r` when `mktime` fails, which yields the zone's local mean
time exactly as gnulib's `mktime_z` does.

### R39-D. ✅ FIXED — `make-hash-table` argument list (31.1)

Odd argument counts are `(error "Odd number of arguments")`; the first
`:test`/`:size`/`:weakness` wins; the last unknown keyword is the one named
(`(make-hash-table :foo 1 :bar 2)` → `:bar`), after the whole list was scanned
and before any value check; a non-symbol `:test` is
`(wrong-type-argument symbolp V)`.

### R39-E. ✅ FIXED — keymap traversal and event symbols

`map-keymap`, `map-keymap-internal`, `map-keymap-sorted`, `copy-keymap`,
`keymap-prompt`, `keymap-canonicalize`, `event-convert-list`,
`internal-event-symbol-parse-modifiers`, `event-modifiers`, `event-basic-type`,
`event-apply-modifier` and `listify-key-sequence` are keymap.c / keyboard.c /
subr.el. `key-description` and `single-key-description` are `push_key_description`:
list events (`(control f2)`), the `NO-ANGLES` argument, `[N]` for a non-character,
and `C-j` where the old code said `LFD`.

### R39-F. ✅ FIXED — smaller items

`map.el`'s generics are reproduced per method (`map-copy`, `map-insert` and
`map-delete` on arrays, the `plist` type of `map-into` / `map-merge`,
`map-put!` returning the value, `(setf (map-elt …))` through `map-put!` then
`map-insert`); `(setf (alist-get K AL nil t #'equal) nil)` compares the new value
with DEFAULT by `eql`, not TESTFN; `seq-remove-at-position` is seq.el's;
`(and-let* ())` is `t`; `propertize` signals `wrong-number-of-arguments` for a
stray property and keeps a repeated property's first position; a marker whose
insertion type is `t` prints `(moves after insertion)`; `\M-X` in a string sets
bit 7; `byte-code-function-p` / `compiled-function-p` are true for a function the
prelude defines (Lisp that Emacs ships compiled) and `interpreted-function-p` is
its complement; `add-display-text-property` / `remove-display-text-property`.

### R39-G. ✅ FIXED — char-tables are `chartab.c`'s tree

A char-table was a sorted run list, so `prin1` printed three header slots and
dropped the rest. It is now the tree Emacs builds — 64 top-level slots of 65536
characters, sub-char-tables of 16, 32 and 128 slots — with `char_table_set`,
`char_table_set_range` and the cached ASCII slot ported step for step, because
the layout is observable: one character stores a chain of sub-tables while a
range covering a whole block stores a value. Under `print-circle` the ASCII
slot and the tree's `[0][0][0]` are one object and print as `#N=` / `#N#`.
`make-char-table` fills the default slot and the extra slots with INIT, as
`Fmake_char_table` does; `length` of a char-table is `MAX_CHAR + 1`, `equal`
descends into it, `copy-sequence` deep-copies it, and `map-char-table`,
`optimize-char-table`, `make-keymap` (and `define-key` / `lookup-key` /
`map-keymap` over its table), `accessible-keymaps` and `where-is-internal`
exist.

### R39-H. ✅ FIXED — text-property intervals

Properties are stored per character, which cannot say where Emacs's intervals
split. Each string and buffer now also records its interval boundaries
(`src/textprop.rs`), and `put-text-property`, `add-text-properties`,
`remove-text-properties`, `set-text-properties` and `add-face-text-property`
split where `textprop.c` does and nowhere else: an interval that merely became
equal to its neighbour stays apart (`#("abcdef" 1 3 (p 1) 3 5 (p 1))`), a new
piece after a split holds its own copy of the plist (no `#1=` where Emacs has
two lists), and `set-text-properties` merges its range into one interval.
`concat`, `substring`, `buffer-substring` and `insert` carry the boundaries of
the propertized source intervals. `format` transfers the properties of the
template through its directives (a directive is one unit) and of `%s` arguments
(extended over right padding; from the start of the field when the template has
intervals), and `replace-match` keeps the properties of NEWTEXT and of the
subject. `next-property-change`, `next-single-property-change`,
`previous-property-change`, `previous-single-property-change` and
`object-intervals` walk the intervals; the `*-char-property-change`,
`get-pos-property` and `get-char-property-and-overlay` functions are
textprop.c's (overlays included for the latter), and `insert-and-inherit` is
`merge_properties_sticky`. Out-of-range START/END signal
`(args-out-of-range START END)`. `define-key` signals
`Key sequence K starts with non-prefix key P`.

### Not followed, and why

- **`eq` on floats.** Emacs boxes floats, so `(let ((x 1.0)) (eq x x))` is `t`
  while `(eq 1.0 1.0)` is `nil`. elisprs floats are `fusevm::Value::Float`
  immediates whose arithmetic the VM compiles natively; giving them identity
  would box every float result.
- **`print-unreadable-function`** (and so `readablep`): the printer runs under a
  host borrow and cannot call back into Lisp.
- **Intervals of an inherited insertion into a buffer**, `sxhash-equal-including-properties`,
  `string-fill` over properties (it runs `fill-region` in a buffer) and
  `intern` keeping a name's properties are not modelled.
- **Unibyte strings.** A string is a Rust `String`, so `"\M-a"` is one character
  with code 225 and `(multibyte-string-p "\M-a")` is `t`. ✅ FIXED in round 57.

## Round 40 — compile-time evaluation, compiler macros, `cl-block` scope and cl lambda lists

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, `(require 'cl-lib)`).
Found by differential probes over cl-lib, closures and macro expansion.
Expectations are in `tests/parity_compile_time_evaluation.rs` and
`tests/parity_cl_block_and_lambda_lists.rs`.

### R40-A. ✅ FIXED — `eval-when-compile` / `eval-and-compile` run at expansion

Both were `(cons 'progn body)`. byte-run.el defines them as
`(list 'quote (eval (cons 'progn body) …))`: in interpreted code the body runs
when the form is **expanded** and the expansion is a constant. So
`(macroexpand '(eval-when-compile (+ 1 2)))` is `'3` (was `(progn (+ 1 2))`), a
`defun` body keeps `'(1 2)` rather than the call, a loop around the form runs
the body once (was once per iteration), and `(let ((x 1)) (eval-and-compile x))`
fails with `(void-variable x)` because the body sees no lexical binding of the
code around it (was `1`). `macroexp--dynvars` exists for `eval-and-compile`'s
lexical argument.

### R40-B. ✅ FIXED — a compiler macro installed by `put` applies

`macroexpand-all` consults a host-side set of symbols that carry a
`compiler-macro` property, and only `function-put` added to it.
`cl-define-compiler-macro` stores the handler with `define-symbol-prop`, so its
macro never applied to eager expansion: `(my-sq3 4)` called the function, and a
`defun` calling it kept the call where Emacs has the handler's expansion. The
note is now taken in `put`, which every route goes through. Together with R40-A,
a compiler macro defined earlier in the same top-level form is already in place
for the forms after it, as in Emacs.

### R40-C. ✅ FIXED — `cl-block` is lexically scoped (cl-macs.el 31.1)

`cl-block` was `(catch 'TAG …)` on an interned symbol, so it was dynamically
scoped: a `cl-return-from` in a *function called from* the block escaped it
(`1`, where Emacs signals `(void-variable --cl-block-outer--)`), and a closure
that outlived its block returned through a later block of the same name (where
Emacs signals `(no-catch (--cl-block-b--) 1)`). The 31.1 macros are ported: the
tag is a fresh cons bound to `--cl-block-NAME--`, `cl-return-from` is
`(cl--block-throw VAR VALUE)`, a side-effect-free body (`cl--safe-expr-p`) drops
the block, and the `cl--block-wrapper` / `cl--block-throw` compiler macros drop
a block nothing returns from, so `(macroexpand-all '(cl-block foo (bar)))` is
`(bar)` and closures print the bodies Emacs prints.

### R40-D. ✅ FIXED — `cl-defun`, `cl-defmacro`, `cl-function` are `cl--transform-lambda`

`cl-defun` was `(defun NAME (&rest --cl-args--) (cl-destructuring-bind …))` and
`cl-function` was plain `function`. cl-macs.el's `cl--transform-lambda`,
`cl--do-arglist`, `cl--do-&aux`, `cl--make-usage-args` and `cl--slet` are now
ported verbatim, which fixes:

- **no implicit block**: `(cl-defun g4 (a) (cl-return-from g4 (* 2 a)) 0)`
  signalled `no-catch`; it returns 8.
- **`cl-function` ignored cl lambda lists**: `(funcall (cl-function (lambda
  (&key (a 3)) a)))` aborted the whole file with an uncatchable compile error,
  and `&key` / `&optional` defaults / destructuring / `&aux` did not parse.
- **arity errors**: a plain arglist stays a plain lambda list, so
  `(wrong-number-of-arguments #[(a b) ((progn (list a b))) (t)] 1)` names the
  closure (was `((a b) 1)`); surplus arguments past the parsed part are
  `(wrong-number-of-arguments NAME TOTAL)`; `func-arity` and the
  `(fn X &key Y)` usage line in the docstring follow.
- `cl-defmethod` / `cl-defgeneric` build methods with `cl-function`, as
  cl-generic.el does, so `(cl-defmethod g ((x integer) &optional (y 3)) …)`
  works (it aborted the file).

Defining `cl--const-expr-val` also brought the existing `cl-member` /
`cl-assoc` compiler macros to life (`(macroexpand-all '(cl-member x y))` is
`(memql x y)`), and `macroexp-parse-body` / `cl--pop2` moved before the first
expansion that needs them. Expectations are in
`tests/parity_cl_block_and_lambda_lists.rs`.

### Still open after round 40

- `setplist` with a `compiler-macro` entry, and a compiler macro on the target
  of a `defalias` (`function-get` follows the alias; the host pre-filter looks
  at the called symbol only), do not reach `macroexpand-all`.
- `cl-defstruct` constructors do not go through `cl-defun`: an unknown or
  value-less keyword is accepted (`(make-q2 :z 1)` is `#s(q2 nil)`; Emacs
  signals `Keyword argument :z not one of (:a)`), and a BOA constructor's
  `&optional (b 7)` default is ignored.
- A `cl-defmacro` defined inside a non-top-level form and called later in the
  same form is compiled as a function call (`invalid-function`), where Emacs's
  interpreter expands it at run time; a plain `defmacro` there works.
- `cl-iter-defun` is void (no `generator.el`).

## Round 41 — `cl-defstruct` constructors

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, `(require 'cl-lib)`,
lexical binding). Expectations are in `tests/parity_cl_defstruct_constructors.rs`.

### R41-A. ✅ FIXED — constructors are cl-macs.el's `cl-defun`s

The keyword constructor was a hand-written `&rest` walk that built the record
from every slot's initform and then `aset` the supplied keywords over it, and a
BOA constructor was a plain `defun` whose lambda list had its `&`-keywords and
per-argument defaults stripped. cl-macs.el emits every constructor as
`(cl-defun NAME (&cl-defs (nil . DESCS) . ARGLIST) DOC (record 'NAME . SLOTS))`,
with `&key` over every slot for the keyword constructor, and
`cl--transform-lambda` (ported in R40-D) supplies the semantics. Measured
divergences, now agreeing:

```text
form                                              was                      Emacs 31.1 / now
(make-q2 :z 1)              ; slot a              #s(q2 nil)               (error "Keyword argument :z not one of (:a)")
(make-q2 :a)                                      #s(q2 nil)               (error "Missing argument for :a")
(make-q2 1)                                       #s(q2 nil)               (error "Keyword argument 1 not one of (:a)")
(make-q2 :a 1 :a 2)                               #s(q2 2)                 #s(q2 1)
(make-r :w 5)               ; (w 1) (h (* w 2))   (void-variable w)        #s(r 5 10)
(make-s :a 1) ; (a (setq cnt (1+ cnt)))           cnt = 1                  cnt = 0
(new-boa 1)   ; (a &optional (b 7) &rest more &key k &aux (z (list a b)))
                                                  (void-variable more)     #s(boa 1 7 nil nil (1 7))
(make-ok :zz 1 :a 2)        ; (&key a &allow-other-keys)
                                                  wrong-number-of-arguments #s(ok 2)
(fboundp 'make-boa)         ; (:constructor new-boa (a))
                                                  nil                      t
(cl-defstruct (p5 (:constructor mk5) (:constructor nil)) a) ; (fboundp 'mk5)
                                                  t                        nil
(documentation 'make-q2)                          nil                      "Constructor for objects of type ‘q2’.\n\n(fn &key A)"
```

The `:constructor` options are read in order as cl-macs.el reads them: a
`(:constructor NAME ARGLIST [DOC])` adds a BOA constructor and leaves the
default keyword constructor in place unless it takes its name, `(:constructor
NAME)` renames the keyword constructor and `(:constructor nil)` drops it.
`cl--arglist-args` is ported alongside `cl--transform-lambda`.

### Not followed, and why

- cl-macs.el emits `cl-defsubst` unless `:noinline`, and eager expansion
  inlines a `cl-defsubst` call through its compiler macro, which binds the
  arguments with a parallel `let`. So in Emacs `(make-r :w 5)` at top level
  signals `(void-variable w)` while `(funcall 'make-r :w 5)` and a
  `(:noinline t)` struct answer `#s(r 5 10)`. elisprs had no
  `cl-defsubst`; it follows since Round 54.

## Oracle drift — what GNU Emacs 31.1 changed under `split-string`, `end-of-file` and `#NrDIGITS`

Every expectation in this tree is measured against **GNU Emacs 30.2** (see the
top of this file), and `scripts/fuzz_parity.sh` refuses any other oracle unless
`EMACS_VERSION_EXPECT` says otherwise. Run against a **31.1** oracle, a 3 000-form
corpus reported 5 divergences — all upstream changes between 30 and 31, not
elisprs bugs. `split-string` has since been followed (below); the other two
remain. They are recorded here so the next run against a 31.x oracle costs a
lookup instead of a re-triage.

### `split-string` — followed since round 38

Emacs 31 rewrote `split-string` (length of STRING first, TRIM built with
`concat`, an index walk instead of `push-one`). elisprs ports the 31.1 function
(R38-C), so the type errors name `sequencep`, and an invalid SEPARATORS regexp is
reached only after TRIM is accepted. `tests/parity_split_string_31.rs` pins it.

### `end-of-file` data: unconditional load path (30) → per-source (31)

Emacs 30 attaches the file being loaded to EVERY `end-of-file`, whatever the read
came from (`src/lread.c`):

```c
static AVOID
end_of_file_error (void)
{
  if (STRINGP (Vload_true_file_name))
    xsignal1 (Qend_of_file, Vload_true_file_name);

  xsignal0 (Qend_of_file);
}
```

Emacs 31 takes the source instead, so only a read **from a file** carries the
path and only a read **from a buffer** carries the buffer; a string reports bare
`(end-of-file)`:

```c
static AVOID
end_of_file_error (source_t *source)
{
  if (from_file_p (source))
    xsignal1 (Qend_of_file, Vload_true_file_name);
  else if (from_buffer_p (source))
    xsignal1 (Qend_of_file, source->object);
  else
    xsignal0 (Qend_of_file);
}
```

So `(read-from-string "")` inside a loaded file answers `(end-of-file "/path/to/file.el")`
on 30 — which is what `make_error_object` reproduces — and `(end-of-file)` on 31.
A bare `--eval` has no `load-true-file-name` and answers `(end-of-file)` on both,
which is why the divergence only appears through the fuzz driver's loaded file.

Retargeting elisprs to 31.x is a decision about which Emacs it tracks, not a bug
fix: making either of these match 31 breaks the 30.2 expectations this file and
the whole corpus are measured against.

### `#NrDIGITS` radix gate: `n < 0` (30) → `n < 2` (31)

Emacs 30.2 checks only the upper bound before handing the digits to
`read_integer` (`src/lread.c`, 4241-4242):

```c
if (c == 'r' || c == 'R')
  {
    /* #NrDIGITS -- radix-N number */
    if (n < 0 || n > 36)
      invalid_radix_integer (n, readcharfun);
    obj = read_integer (readcharfun, n);
```

Emacs 31.1 rejects a radix under 2 at the same gate (4026-4027):

```c
		    /* #NrDIGITS -- radix-N number */
		    if (n < 2 || n > 36)
		      invalid_radix_integer (n, source);
```

So on 30 a radix of 0 or 1 reaches `read_integer`, whose leading-zero branch
sets `valid = 1` before any digit is tested; `string_to_number` then reads its
own leading digit with `digit_to_number`, which in radix 1 still calls `0`
digit 0 and in radix 0 finds no digit at all.

Measured, `emacs -Q --batch` on 31.1, against what the 30.2 source produces:

```text
form        30.2 (elisprs)                             31.1
#1r0        0                                          (invalid-read-syntax "integer, radix 1")
#1r00       0                                          (invalid-read-syntax "integer, radix 1")
#0r0        nil                                        (invalid-read-syntax "integer, radix 0")
#0r00       nil                                        (invalid-read-syntax "integer, radix 0")
#1r1        (invalid-read-syntax "integer, radix 1")   same
#37r1       (invalid-read-syntax "integer, radix 37")  same
```

The drift is confined to the all-zeros spelling, which is the only digit string
a radix under 2 can accept. Every spelling whose digits the radix cannot supply
is rejected on both versions with the same text, because the message comes from
`invalid_radix_integer` either way. `tests/parity_read_labels.rs`
(`radix_under_two_follows_the_thirty_two_gate`) pins the 30.2 column.

## Round 42 — fileio.c's file names, integer `format`, regexp postfix runs and `\=`, reader escapes, the mark

**Oracle: GNU Emacs 31.1** (`/opt/homebrew/bin/emacs`, `emacs -Q --batch -l
scripts/fuzz/drive.el`, i.e. `*scratch*` in `lisp-interaction-mode`, cl-lib /
seq / subr-x required). Found by differential probes over file names,
`format` flags, regexp syntax, reader escapes, buffer editing commands and the
mark.

### R42-A. ✅ FIXED — the file-name primitives are fileio.c's

`file-name-directory`, `file-name-nondirectory`, `file-name-as-directory`,
`directory-file-name`, `directory-name-p`, `file-name-concat`,
`file-name-absolute-p` and `expand-file-name` were prelude approximations.
They are now `src/fileio.rs`, a port of the Unix branch of each C function
(no file name handlers). Measured, now agreeing:

```text
form                                   was                         Emacs 31.1 / now
(directory-file-name "/a/b///")        "/a/b//"                    "/a/b"
(directory-file-name "//")             "/"                         "//"
(directory-file-name "///")            "//"                        "/"
(expand-file-name "/..")               "/"                         "/.."
(expand-file-name "/a/b/../../../c")   "/c"                        "/../c"
(expand-file-name "//a")               "/a"                        "//a"
(expand-file-name "a" 'b)              (wrong-type-argument …)     "/a"
(expand-file-name "~nobodyxyz/x")      "~nobodyxyz/x"              "<default-directory>~nobodyxyz/x"
(file-name-absolute-p "~nobodyxyz/x")  t                           nil
(file-name-concat nil "a")             (wrong-type-argument …)     "a"
(file-name-directory 'a)               (… sequencep a)             (wrong-type-argument stringp a)
```

`~USER` is resolved with `getpwnam`, an already-canonical absolute name comes
back as the same object, and a NUL byte is `(wrong-type-argument filenamep
NAME)`. `file-name-case-insensitive-p` is fileio.c's too (`pathconf
(_PC_CASE_SENSITIVE)` on macOS, case-sensitive elsewhere).

files.el's `file-name-extension`, `file-name-sans-extension`, `file-name-base`,
`file-name-split`, `file-name-quote`/`-unquote`/`-quoted-p`, `file-local-name`
and `abbreviate-file-name` (with `directory-abbrev-alist` and
`abbreviated-home-dir`), env.el's `substitute-env-vars` and
`substitute-env-in-file-name`, and fileio.c's `substitute-in-file-name` are
ported. So `(file-name-extension "foo.c.~1~")` is `"c"` (was `"~1~"`),
`(file-name-split "//a//b")` is `("/" "a" "b")` (was `("" "" "a" "" "b")`),
`(file-name-unquote "/:")` is `"/"` (was `""`), `(abbreviate-file-name
(getenv "HOME"))` is `"~"`, and `substitute-in-file-name` exists.
Expectations: `tests/parity_fileio_names.rs`.

### R42-B. ✅ FIXED — integer conversions in `format` are `styled_format`'s

`%o`/`%x`/`%X` ignored the `+` and space flags, a precision did not turn the
`0` flag off, `%#.0o` of 0 was `""`, `%#.3o` of 1 was `"0001"`, and a
bignum's precision did not count its sign. The integer branch now builds the
field from the C's pieces (sprintf output, prefix array, excess-precision
zeros, padding):

```text
form                              was            Emacs 31.1 / now
(format "% x" 10)                 "a"            " a"
(format "%+#o" 8)                 "010"          "+010"
(format "%05.2x|" 1)              "00001|"       "   01|"
(format "%#.0o" 0)                ""             "0"
(format "%#.3o" 1)                "0001"         "001"
(format "%+.0x|" 0)               "|"            "+|"
(format "%.25x" (- (expt 2 70)))  26 characters  "-000000400000000000000000"
```

Expectations: `tests/parity_format_integers_and_lengths.rs`.

### R42-C. ✅ FIXED — `length<`, `length>`, `length=` and `string-width`

The comparisons were `(< (length SEQ) N)`, so a dotted list signalled where
fns.c stops walking at LENGTH (`(length< '(1 2 . 3) 3)` is t), a float LENGTH
was accepted (Emacs: `(wrong-type-argument fixnump 2.0)`), and `(length= LIST
-1)` was not short-circuited. `length_internal` is ported, including its
32-bit `int` parameter and the cycle check for a LENGTH of `#xffff` or more.
`string-width` ignored FROM and TO (`(string-width "abc" 1 2)` was 3; now 1,
validated like `substring`). Same test file.

### R42-D. ✅ FIXED — regexp postfix runs, intervals on repeats, `^`/`$` context, `\=`

- A run of postfix operators is one operator in regex-emacs.c (`a**` = `a*`,
  `a+*` = `a*`, `a?+` = `a*`, `a*??` = `a*?`); fancy-regex rejected or
  misread them (`Target of repeat operator is invalid`, `a?+` possessive).
- A postfix operator or interval after a repeated expression applies to the
  whole of it (`a\{2\}*` matches an even number of `a`s, `a*\{2\}`,
  `a\{1\}\{2\}`); the translation now wraps the repeated atom in `(?:…)`.
- With nothing to repeat, a valid `\{N\}` is a literal `{` (`unfetch_interval`).
- `^` is an anchor only at the start or after `\(`, `\(?:`, `\(?N:`, `\|`
  (`at_begline_loc_p`), `$` only at the end or before `\)`/`\|`
  (`at_endline_loc_p`); elsewhere they are ordinary characters. `(string-match
  "a^b" "a^b")` was nil.
- `\=` matched the empty string everywhere. It is point: in a string it never
  matches, in a buffer it is a lookbehind for exactly point's offset, so a
  backward search and `looking-back` (whose `\(?:RE\)\=` this fixed) see it.

Expectations: `tests/parity_regexp_postfix_runs_and_point.rs`.

### R42-E. ✅ FIXED — the reader's `\x`, `\u`/`\U` and `\N{…}` escapes

Ported from `read_char_escape`: `\x` range checking (`Hex character out of
range: \x10000000...`) and its message for no digits, `\u`/`\U`'s three
messages (`Malformed Unicode escape: \u12`, `Non-hex character used for
Unicode escape: g (103)`, `Non-Unicode character: 0x110000`), `\N` needing its
brace, an ASCII non-empty name and a non-surrogate `U+` scalar, and
`read_char_literal`'s raw-byte collapse (`?\xfffffff` is 264241407, was
268435455). Expectations: `tests/parity_reader_char_escapes.rs`.

### R42-F. ✅ FIXED — the mark is a marker, and simple.el drives it

The mark was a bare position and `set-mark` did not activate it: `(progn
(set-mark 1) mark-active)` was nil, `mark-marker`, `region-active-p`,
`use-region-p`, `region-noncontiguous-p`, `region-bounds`, `deactivate-mark`,
`activate-mark`, `pop-mark`, `exchange-point-and-mark` and
`save-mark-and-excursion` were void, and `push-mark` kept no global mark ring.
The buffer's mark is now one marker object (`mark-marker`), and simple.el's
mark functions are ported over it. `region-beginning`/`region-end` are
editfns.c's `region_limit` (`mark-inactive` in Transient Mark mode without
`mark-even-if-inactive`, the mark end clipped to the accessible portion).
Not followed: the PRIMARY-selection update and the region highlight in
`deactivate-mark` (no window system, no windows).

Also ported: `transpose-regions` (editfns.c — text, text properties with the
C's interval clearing, point and markers), simple.el's `zap-to-char`,
`kill-whole-line`, `mark-word`, `upcase-dwim`/`downcase-dwim`/`capitalize-dwim`,
misc.el's `zap-up-to-char`, lisp.el's `mark-sexp`, `kill-sexp`,
`backward-kill-sexp`. Expectations: `tests/parity_mark_and_transpose_regions.rs`.

### Still open after round 42

- `\cC` / `\CC` category escapes in regexps (no category tables).
- `\N{NAME}` for a Unicode character name (no name table); only `\N{U+X}`.
- Raw bytes and unibyte strings: `(string 4194303)` drops the character,
  `"\200"` reads as U+0080, `(string-limit "héllo" 3 nil 'utf-8)` is not
  encoded; `encode-coding-string`, `decode-coding-string`. ✅ FIXED in
  round 57. `split-char` and `get-char-code-property` are still void.
- `process-environment` is void (`getenv`/`setenv` use the process
  environment directly).
- `#@NNN` lazy-string skipping in a string source.
- `match-substitute-replacement` without STRING uses the last string match;
  Emacs uses the current buffer.
- Void: `forward-paragraph`/`backward-paragraph`, `forward-sentence`,
  `fill-region`/`fill-paragraph`, `indent-region`, `indent-rigidly`,
  `comment-region`, `goto-line`, `what-line`, `count-words-region`,
  `split-line`, `beginning-of-line-text`, `cycle-spacing`,
  `upcase-initials-region`, `file-truename`, `occur`/`replace-string`/
  `replace-regexp`/`query-replace`, `yank-pop`, `append-next-kill`,
  `transpose-sexps`, `beginning-of-defun`/`end-of-defun`/`narrow-to-defun`,
  `insert-pair`/`delete-pair`, `check-parens`, `buffer-local-set-state`.
- Before/after-change hooks and undo for `transpose-regions`.

## Round 43 — the preloaded editing libraries, category tables, fields, `process-environment`, `#@`

**Oracle: GNU Emacs 31.1** (`/opt/homebrew/bin/emacs`, `emacs -Q --batch -l
scripts/fuzz/drive.el`). Found by differential probes over paragraph, fill,
indentation and comment commands, the `\cC` escape, fields, the environment
and the reader's `#@`. Closed from round 42's open list: `\cC`/`\CC`,
`process-environment`, `#@NNN` in a string source, `forward-paragraph`,
`forward-sentence`, `fill-region`/`fill-paragraph`, `indent-region`,
`indent-rigidly`, `comment-region`, `goto-line`, `what-line`,
`count-words-region`, `split-line`, `beginning-of-line-text`,
`upcase-initials-region`, `append-next-kill`, `transpose-sexps`,
`beginning-of-defun`/`end-of-defun`/`narrow-to-defun`,
`insert-pair`/`delete-pair`, `check-parens`.

### R43-A. ✅ FIXED — paragraphs.el, fill.el, indent.el and newcomment.el are loaded verbatim

All four are preloaded by loadup.el; none of their functions existed
(`(forward-paragraph)` was `void-function`). They are now prelude segments,
byte for byte (`src/lisp/`). What they reach for in C was added: editfns.c's
fields (R43-C), minibuf.c's `minibufferp` and `minibuffer-prompt-end`,
character.c's `char-script-table` (empty: characters.el's script data is not
loaded), keyboard.c's `overriding-terminal-local-map`/`overriding-local-map`,
charset.c's `char-charset`/`charset-after` (over the `ascii`, `unicode`,
`eight-bit` and `emacs` charsets only), textprop's
`insert-before-markers-and-inherit`, insdel.c's change-hook variables, subr.el's
`combine-change-calls` and the global keymap tree (`esc-map`, `ctl-x-map`,
`global-map`, `use-global-map`/`current-global-map`; bindings.el is not
loaded). `enable-multibyte-characters` is t and, as buffer.c's
SYMBOL_NOWRITE variable, `setting-constant` for `setq`, `let` and
`set-default`.

```text
form                                                          was                 Emacs 31.1 / now
(forward-paragraph) in "a b c. d e f.  g h\n\nnext para\n"   void-function       20
(fill-region …) at fill-column 20                             void-function       "aaa bbb ccc ddd eee\nfff …"
(fill-paragraph) in ";; aaa bbb … iii\n;; jjj kkk"            void-function       ";; aaa bbb ccc\n;; ddd eee fff\n…"
(indent-rigidly 1 (point-max) 2) in "a\nb\nc"                void-function       "  a\n  b\n  c"
(comment-region …) with comment-start "# "                    void-function       "# abc\n# def"
(setq enable-multibyte-characters nil)                        void-variable       (setting-constant enable-multibyte-characters)
```

simple.el's `goto-line`, `count-words-region`, `what-line`, `split-line`,
`newline-and-indent`, `forward-`/`backward-to-indentation`,
`delete-all-space`, `beginning-of-buffer`, `delete-backward-char`,
`mark-whole-buffer`, `append-next-kill`, `kill-forward-chars`,
`backward-delete-char-untabify`, `insert-buffer`, `prepend-to-buffer`,
`copy-to-buffer`, `transpose-sexps`, `forward-unix-word`,
`unix-word-rubout`, `unix-filename-rubout`, `do-auto-fill` and
`auto-fill-mode`; lisp.el's defun motion (`beginning-of-defun`,
`end-of-defun`, `mark-defun`, `narrow-to-defun`), `insert-pair`,
`insert-parentheses`, `delete-pair`, `raise-sexp`,
`kill-backward-up-list` and `check-parens`; and text-mode.el's
`center-line`/`center-region`/`center-paragraph` are verbatim too
(`src/lisp/simple-31.el`). `upcase-initials-region` is casefiddle.c's
CASE_CAPITALIZE_UP over the region. Expectations:
`tests/parity_paragraphs_fill_indent.rs`,
`tests/parity_simple_and_lisp_commands.rs`.

### R43-B. ✅ FIXED — category tables and `\cC` / `\CC`

`(string-match "\\cg" "aλb")` was `(invalid-regexp "… Invalid escape: \\c")`
and `char-category-set` was void. category.c is ported
(`src/lisp/category-c.el`): category sets are 128-bit bool-vectors, a table
keeps docstrings in extra slot 0 and its `equal`-shared sets in slot 1,
`modify-category-entry` walks the table's runs (`char_table_ref_and_range`,
via the `--char-table-run-end--` subr), `set-category-table` is per buffer.
`\cC`/`\CC` compile to the character class the current table gives category
C, and a compiled pattern is cached under the table's fingerprint the way
`\sC` is under the syntax table's. `\c` at the end of a pattern is `Premature
end of regular expression`.

The standard table holds every characters.el form that defines a category or
modifies an entry over literal Unicode ranges: `(string-match "\\c|" "ab中c")`
is 2, `(string-match "\\ca" "中a")` is 1. Expectations:
`tests/parity_categories.rs`.

### R43-C. ✅ FIXED — fields

`field-beginning`, `field-end`, `field-string`, `field-string-no-properties`,
`delete-field` and `constrain-to-field` were void. They are editfns.c's
`find_field` and `Fconstrain_to_field`, including the `boundary` field,
ESCAPE-FROM-EDGE, ONLY-IN-LINE, INHIBIT-CAPTURE-PROPERTY and
`inhibit-field-text-motion`. Expectations:
`tests/parity_fields_and_editfns_primitives.rs`.

### R43-D. ✅ FIXED — `process-environment`, `getenv`, `setenv`, subprocess environments

`process-environment` was void and `getenv`/`setenv` read and wrote the real
environment. Now callproc.c's `set_initial_environment` builds
`process-environment` and `initial-environment` (per run, never from a cache
image), `getenv-internal` is the C, `getenv`/`setenv`/`setenv-internal`/
`with-environment-variables` are env.el's, and `call-process`,
`process-lines` and `shell-command-to-string` start their child with
`make_environment_block`'s environment (first entry wins, a lone `NAME`
removes it, `PWD` from `default-directory`, `DISPLAY` from
`initial-environment`). fileio.c's `get_homedir` reads `HOME`, `LOGNAME` and
`USER` with `egetenv`, so `~` follows `process-environment`;
`abbreviated-home-dir` is fixed at startup as startup.el leaves it.
`set-time-zone-rule` (timefns.c `tzlookup` with SETTZ) is ported, which
`setenv` of `TZ` calls, and `current-time-zone` is timefns.c's (`%Z` and the
decoded offset; it answered nil for every name).

```text
form                                                                  was                    Emacs 31.1 / now
(let ((process-environment (cons "FOOZZ=1" process-environment)))     void-variable          "1"
  (getenv "FOOZZ"))
(let ((process-environment (list "HOME=/h"))) (expand-file-name "~"))  the real $HOME        "/h"
(current-time-zone 0 3600)                                            (3600 nil)             (3600 "+01")
```

Expectations: `tests/parity_process_environment.rs`.

### R43-E. ✅ FIXED — `#@NNN` in a string or buffer

`(read-from-string "#@4 abc def")` was `(invalid-read-syntax "#@")` (Emacs:
`(end-of-file)`, the skip running to the end).
lread.c's `skip_lazy_string` is ported for the reader's sources, which are
never file streams: the count is read and the text through the next `\037`
(or to the end) is skipped, `#@00` reads nil and skips everything, and an
overflowing count is `(invalid-read-syntax "#@")`. Expectations:
`tests/parity_reader_lazy_strings.rs`.

### R43-F. ✅ FIXED — `char-after`/`char-before` positions, `get-buffer-create` of a buffer

`(char-after "x")` was `(wrong-type-argument integerp "x")` and a bignum
position signalled; both are `fix_position` now (`integer-or-marker-p`, a
bignum is out of range). `(get-buffer-create BUFFER)` signalled `stringp`;
buffer.c's `Fget_buffer` returns a buffer object as it is, killed or not.
Expectations: `tests/parity_fields_and_editfns_primitives.rs`.

### Not followed, and why

- characters.el's category forms that go through charset code-point maps
  (`map-charset-chars`), the Unicode property tables (bidi `?L`/`?R`, base
  `?.`, combining `?^`, digit `?6`) or that also set syntax or case entries
  (Lao, Thai, Tibetan, Tai Viet, the Latin/Greek/Cyrillic case block) are not
  loaded, so `(string-match "\\cg" "aλb")` is nil (Emacs: 1) and
  `(category-set-mnemonics (char-category-set ?a))` is `"al"` (Emacs:
  `".Lalr"`). There are no charset tables to drive them.
- env.el's coding steps (`encode-coding-string` with
  `locale-coding-system`) are the identity.

### Still open after round 43

- `beginning-of-line`, `end-of-line`, `line-beginning-position` and
  `line-end-position` ignore fields (editfns.c constrains them with
  `constrain-to-field`); they are open-coded Rust subrs.
- Insertions and deletions never run `before-change-functions`,
  `after-change-functions` or `first-change-hook`.
- `indent-to` and `insert-char` with INHERIT do not inherit text properties
  (`Findent_to` inserts with inheritance), so `set-left-margin` leaves the
  indentation it adds outside the `left-margin` interval.
- No undo: `buffer-undo-list` records nothing and `primitive-undo`,
  `undo-boundary`, `atomic-change-group`/`cancel-change-group` are void, so
  `cycle-spacing` and replace.el's `perform-replace` (`replace-string`,
  `replace-regexp`, `query-replace`, `how-many`, `keep-lines`,
  `flush-lines`) are not loaded.
- No windows: `end-of-buffer`, `yank-pop` and `append-to-buffer` are not
  loaded (`window-buffer`, `set-window-start`, `get-buffer-window-list`).
- `delete-forward-char` needs `find-composition` (composite.c).
- `current-bidi-paragraph-direction` (xdisp.c) is void, so
  `indent-rigidly-left`/`-right`/`-to-tab-stop` signal.
- `emacs-lisp-mode` and the other major modes are void.

## Round 44 — change hooks, field-aware lines, undo, `end-of-file` per source

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l scripts/fuzz/drive.el`).
Closed from round 43's open list: the change hooks, fields in the line
functions, `indent-to`/`insert-char` inheritance, undo and `cycle-spacing`,
and the `end-of-file` data drift.

### R44-A. ✅ FIXED — insdel.c's change hooks run around every modifying primitive

No edit ran `before-change-functions`, `after-change-functions` or
`first-change-hook`, and none set `deactivate-mark`. A subr body holds the
host borrow and cannot call Lisp, so `src/modhooks.rs` runs that part from
`host::call_function`, around the subr: `insert` (one change per argument),
`insert-before-markers`, `insert-char`, `indent-to`, `delete-region`,
`delete-and-extract-region`, `delete-char` (KILLFLAG now calls
`kill-forward-chars`, as cmds.c does), `erase-buffer` (widened first),
`replace-match`, `transpose-regions`, the case-region primitive,
`insert-file-contents` and the text-property primitives (only when they
change something). `elisprs--signal-before-change` /
`elisprs--signal-after-change` are `signal_before_change` /
`signal_after_change`: `inhibit-modification-hooks` bound to t while they
run, a signalling hook reset to nil.

```text
form                                                              was    Emacs 31.1 / now
(insert "ab" "cd") etc. with logging hooks (see test)             nil    ((b 1 1 "") (a 1 3 0 "ab") …)
(with-temp-buffer (setq deactivate-mark nil) (insert "a")
  deactivate-mark)                                                nil    t
```

### R44-B. ✅ FIXED — `line-beginning-position` & co. respect fields

`line-beginning-position`, `line-end-position`, `beginning-of-line` and
`end-of-line` are editfns.c's / cmds.c's: the `pos-bol`/`pos-eol` position
constrained with `constrain-to-field` (ONLY-IN-LINE t; ESCAPE-FROM-EDGE when
`bol`'s count is non-zero). The constraint is skipped when the buffer has no
text properties and no overlays, where it cannot move anything.
`beginning-of-line`/`end-of-line` check a non-nil N with `fixnump`.

### R44-C. ✅ FIXED — `insert-char` with INHERIT and `indent-to` inherit properties

`Findent_to` inserts with `Finsert_char (…, Qt)`; both now inherit as
`insert-and-inherit` does, so `set-left-margin` leaves one `left-margin`
interval over the reindented text.

### R44-D. ✅ FIXED — undo

`buffer-undo-list` recorded nothing and `undo-boundary` / `primitive-undo`
were void. undo.c is ported in `src/host.rs`: `record_insert` (merging),
`record_delete` (the text with its properties, `-POS` when point is at its
end, marker adjustments newest marker first), `record_change` (the case and
replace-in-place primitives, `transpose-regions` with the C's one-or-two
change split), `record_property_change` (each interval and property a
text-property primitive changes), `record_first_change` (`(t . 0)`),
`record_point` after an `undo-boundary`. simple.el's undo functions and
subr.el's change groups are verbatim (`src/lisp/undo-31.el`), and
`cycle-spacing` (which needs them) joined simple-31.el. Also ported:
`recent-auto-save-p`, `visited-file-modtime` (0: no buffer visits a file),
`unlock-buffer` (no file locks), `buffer-base-buffer` (no indirect buffers).

### R44-E. ✅ FIXED — `end-of-file` data per source; a load reads form by form

The `end-of-file` drift recorded under "Oracle drift" is followed now: a
string source is bare `(end-of-file)` even while a file loads, `(read BUFFER)`
is `(end-of-file BUFFER)`, and a truncated form in a loaded file is
`(end-of-file LOAD-BUFFER)` — the killed ` *load*` buffer. A loaded file is
read one form at a time (`readevalloop`), so the forms before a truncated
one have run; it was read whole first and nothing ran.
`tests/parity_end_of_file_data.rs` and `examples/error-data.el` pinned the
Emacs 30 datum (the file name); both are re-measured against 31.1 in their
own commit, and GNU Emacs 31.1 itself fails the old `error-data.el` test.

### Also

- `invisible-p` (xdisp.c, with `invisible_prop`) and `unread-command-events`.

### Still open after round 44

- `undo` itself needs `selected-window` / `minibuffer-window`: there are no
  windows (nor `end-of-buffer`, `yank-pop`, `append-to-buffer`).
- replace.el (`perform-replace`, `replace-string`, `replace-regexp`,
  `how-many`, `keep-lines`, `flush-lines`) needs windows and faces
  (`replace-highlight`, `isearch-lazy-highlight-new-loop`, `facep`).
- `undo-auto--undoable-change` is not called on a change (no timers).
- Printing to a buffer (`princ` etc. with a buffer or marker destination),
  `move-to-column` with FORCE, `call-process` output and
  `subst-char-in-region`'s per-character records run no change hooks / make
  Emacs's undo records only approximately.
- Overlay modification hooks and the `modification-hooks` /
  `insert-in-front-hooks` / `insert-behind-hooks` text properties.
- `read` from a function stream signals `wrong-type-argument stringp`.
- `eval-buffer`, `eval-region` are void.
- `current-bidi-paragraph-direction` (needs Unicode bidi classes) and the
  rest of characters.el's category data (needs charset and Unicode property
  tables) are still missing.

## Round 45 — windows and frames, replace.el, the remaining change hooks, `eval-buffer`

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l scripts/fuzz/drive.el`).
Closed from round 44's open list: windows (`undo`, `end-of-buffer`,
`yank-pop`, `append-to-buffer`), replace.el, `undo-auto--undoable-change`,
the change hooks of printing to a buffer, `move-to-column` FORCE,
`call-process` output and `subst-char-in-region`, overlay and text-property
modification hooks, `read` from a function, `eval-buffer`, `eval-region`.

### R45-A. ✅ FIXED — the window and frame objects of batch Emacs

`(selected-window)` was void. `src/window.rs` ports what window.c and
frame.c give a batch session: the terminal frame `F1` (80x25, its parameter
alist, its buffer list), the root window `#<window 1 on *scratch*>` (80x24
with a mode line) and the minibuffer window `#<window 2 on  *Minibuf-0*>`,
window objects and window configurations (`type-of` `window`, `frame`,
`window-configuration`). Ported: `selected-window`, `minibuffer-window`,
`window-buffer`, `window-point` (the buffer's point for the selected
window), `window-start`, `window-end` (`Z`: batch never displays),
`set-window-point`, `set-window-start`, `set-window-buffer` (dedication,
`unshow_buffer`, `last_window_start`, prev/next buffer discard, and its
`record-window-buffer` call), `select-window` (with `record_buffer`),
`window-list`, `window-list-1`, `next-window`, `get-buffer-window`, window
parameters, dedication, prev/next buffers, sizes, `frame-parameters`,
`frame-parameter`, `modify-frame-parameters`, `window-system`,
`current-window-configuration` / `set-window-configuration`, `other-buffer`
and `bury-buffer-internal`. `buffer-list` follows `record_buffer` /
`bury-buffer` order, and a killed buffer shown in a window is replaced there
(`replace_buffer_in_windows`); killing the current buffer makes
`other-buffer` current, as `Fkill_buffer` does. Window points and starts move
with edits.

window.el's `switch-to-buffer`, `bury-buffer`, `get-buffer-window-list`,
`count-windows`, `one-window-p`, `record-window-buffer`,
`display-buffer-record-window` and the window-group functions, subr.el's
`with-selected-window` / `save-window-excursion`, frame.el's `frame-width` /
`frame-height` and simple.el's `end-of-buffer`, `yank-pop`, `append-to-buffer`
are verbatim (`src/lisp/window-31.el`); `yank` sets `yank-window-start` as
simple.el's does. `undo` works. Also ported: `set-buffer-major-mode`,
`get-scratch-buffer-create`, `delete-auto-save-file-if-necessary`.

Measured quirk followed: after any `set-window-configuration` batch Emacs's
root window is 23 lines tall (`(save-window-excursion nil)` then
`(window-total-height)` is 23).

### R45-B. ✅ FIXED — replace.el, faces and timers

replace.el's `perform-replace` and the commands over it (`replace-string`,
`replace-regexp`, `query-replace` …, `how-many`, `keep-lines`, `flush-lines`,
`copy-matching-lines`) are verbatim with isearch.el's search core and its
faces (`src/lisp/replace-31.el`). Faces: xfaces.c's global table
(`face--new-frame-defaults`, `internal-make-lisp-face`,
`internal-lisp-face-p`; a face's global vector is all `unspecified`, as in
batch), faces.el's `facep`, `make-face`, `make-empty-face`, `face-list`, and
`face-spec-set` now defines the face. timer.el is verbatim (timers are made
and listed; nothing runs them), `redisplay` answers t.

### R45-C. ✅ FIXED — the remaining change hooks and undo records

- Printing to a buffer or marker (`princ`, `prin1`, `print`, `terpri`,
  `write-char`) is one change at the insertion point of that buffer.
- `move-to-column` with FORCE is indent.c's sequence of changes:
  `insert-char` with inheritance, the tab deleted, `indent-to`.
- `call-process` output is a change at point.
- `subst-char-in-region` is a Rust port of editfns.c: one `modify_text` from
  the first changed character, `record_change` per character, the after-change
  call over the changed stretch only, NOUNDO with `buffer-undo-list` t for
  the duration and the modified flag left as it was.
- `prepare_to_modify_buffer` calls `undo-auto--undoable-change` when undo is
  recorded, runs textprop.c's `verify_interval_modification` (`text-read-only`
  for read-only text, with `inhibit-read-only` and stickiness; the
  `modification-hooks` text property), and `signal_before_change` /
  `signal_after_change` run buffer.c's `report_overlay_modification`
  (overlay `modification-hooks`, `insert-in-front-hooks`,
  `insert-behind-hooks`) and, after an insertion, the text properties'
  `insert-behind-hooks` / `insert-in-front-hooks`.

### R45-D. ✅ FIXED — `read` from a function; `eval-buffer`, `eval-region`

`(read FUNCTION)` signalled `wrong-type-argument stringp`; it now calls
FUNCTION for characters until an object is complete and gives back the one
read past it. lread.c's `readevalloop` is ported for `eval-buffer` (the
buffer's `lexical-binding` cookie, point preserved, PRINTFLAG) and
`eval-region` (each form read with the region narrowed, evaluated outside,
READ-FUNCTION); `values` is not special, as in Emacs.

### Not followed, and why

- `read` from a function: the values read and the final position of the
  stream match, but the calls do not: Emacs unreads the delimiter after
  every atom inside a list (`(a b)` gives back ` ` and `)`); elisprs gives
  back only the character read past the whole object.
- `split-window`, `delete-window`, `recenter`, `window-at`, `window-edges`,
  pixel sizes and terminals are not modelled; the window tree is one leaf.
- `face-list` holds the faces elisprs defines, not the 186 of a dumped Emacs,
  and face IDs differ accordingly.

### Still open after round 45

- `current-bidi-paragraph-direction` and the rest of characters.el's
  category data (Unicode property and charset tables).
- `pop-to-buffer` / `display-buffer` (window.el's display machinery).
- `terpri` with ENSURE into a buffer runs no change hooks.

## Round 46 — subprocess working directory, `exec-path` search, subr.el's `process-lines`

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, each form wrapped in
`(condition-case e FORM (error e))`). Round 43 gave subprocesses
`process-environment`; how the child is located and where it runs were
still the Rust defaults.

### R46-A. ✅ FIXED — a subprocess runs in `default-directory`

`call-process`, `process-lines` and `shell-command-to-string` ran the child
in elisprs's own working directory. They now go through callproc.c's
`get_current_directory`: `default-directory` (or `~` when it is not a
string), expanded, without its trailing slash and `/:` quoting, must pass
`file_accessible_directory_p` (`access ("DIR/", F_OK)`), or the call signals
`report_file_error ("Setting current directory", default-directory)`. `PWD`
in the child's environment is that expanded directory.

```text
form                                                              was        Emacs 31.1 / now
(let ((default-directory "/")) (process-lines "pwd"))            (CWD)      ("/")
(let ((default-directory "/nonexistent-dir/")) (call-process      0          (file-missing "Setting current directory"
  "pwd"))                                                                       "No such file or directory" "/nonexistent-dir/")
(let ((default-directory "/etc/passwd")) (process-lines "pwd"))  (CWD)      (file-error "Setting current directory"
                                                                                "Not a directory" "/etc/passwd")
```

### R46-B. ✅ FIXED — programs are found on `exec-path`

The program was resolved by `std::process::Command`, which searches the
`PATH` of the child's environment, so `(let ((process-environment (list
"PATH=/x"))) (call-process "env"))` failed and `(let ((exec-path nil))
(call-process "env"))` succeeded — both the other way round in Emacs.
`call-process` now runs `openp (Vexec_path, PROGRAM, exec-suffixes, X_OK)`:
an absolute or `~` name is tried once, any other is expanded against each
`exec-path` element (nil meaning `default-directory`), and the first
executable non-directory wins; otherwise `(file-missing "Searching for
program" "No such file or directory" PROGRAM)`.

`exec-path` is built at startup from `PATH` (`init_callproc`), and a
bytecode-cache hit restored the value of the run that wrote the cache, so a
changed `PATH` was ignored on warm runs. It is now rebuilt per run, with
`process-environment`.

### R46-C. ✅ FIXED — `process-lines` is subr.el's

`process-lines` was a Rust subr that signalled `"false exited with non-zero
status"`; `process-lines-handling-status` and `process-lines-ignore-status`
were void. All three are subr.el's (over `call-process` into a temporary
buffer), so a failure is `(error "false exited with status 1")`, a
STATUS-HANDLER sees the exit status, and `(subrp (symbol-function
'process-lines))` is nil as in Emacs.

Expectations: `tests/parity_process_environment.rs`.

### Still open after round 46

- The child's environment reaches it in sorted order (`Command::envs`), not
  `make_environment_block`'s order, which only a program printing its whole
  environment can see.
- `shell-command-to-string` runs `sh`; Emacs runs `shell-file-name`
  (`$SHELL`, else `/bin/sh`) with `shell-command-switch`, and neither
  variable is defined.
- `call-process` ignores INFILE and DISPLAY, and a child killed by a signal
  answers -1 where Emacs answers the signal's description string.
- `file-truename` and `file-chase-links` are void.

## Round 47 — `read` from a function as `read0` reads, the `#` dispatch, empty prints

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l scripts/fuzz/drive.el`).
Closed from round 45's open list: the calls `read` makes on a function
stream, and `terpri` with ENSURE into a buffer.

### R47-A. ✅ FIXED — `read` from a function calls it as lread.c does

Round 45 fed the characters to the string reader after each call, so the
stream function saw one give-back for the whole object, a vector, a `#x`
integer or a list with a comment or a dotted tail failed to read, and a
function answering -1 (or anything but a character) at the end made the
loop spin forever. `src/lread_fn.rs` ports the character consumption of
`read0` and its helpers (`read_char_literal`, `read_string_literal`,
`read_char_escape`, `read_integer`, `read_bool_vector`,
`skip_lazy_string`, `skip_space_and_comments`): the same `readchar` and
`unreadchar` calls, in order, with `read0`'s syntax errors; the object is
built from the characters read. A nil stream is `standard-input`.

```text
text read      Emacs 31.1 calls (char, (un C) = given back)          was
(a b)          40 97 32 (un 32) 32 98 41 (un 41) 41                   40 97 32 98 41
(a . b c)      … 98 32 (un 32) 32 99 (un 99) 99 → (invalid-read-syntax "expected )")
#x1f;c         35 120 49 102 59 (un 59) → 31                          (invalid-read-syntax "#")
"  " then -1   32 32 -1 → (end-of-file)                               never returned
```

### R47-B. ✅ FIXED — the reader's `#` dispatch

- `#s` not followed by `(` is `(invalid-read-syntax "#sC")` (the buffered
  text), `#s()` is `(invalid-read-syntax "#s")`, and a record's type slot
  may be any object (`#s(1 2)` is a record of type 1).
- `#$` reads as the value of `load-file-name`.
- `read-circle` is defined (t); bound to nil, `#N=` and `#N#` are invalid
  syntax.
- `#^[…]` reads a char-table (checked by `char_table_from_rev_list`) and
  `#^^[…]` a sub-char-table inside it (`sub_char_table_from_rev_list`'s
  size, depth and minimum-character errors), so a printed char-table, also
  under `print-circle`, reads back `equal`.

### R47-C. ✅ FIXED — printing nothing into a buffer runs the after-change functions

print.c's `print_finish` always calls `signal_after_change`, and
`insert_1_both` of no characters returns before `prepare_to_modify_buffer`.
`(terpri BUF t)` at the beginning of a line and `(princ "" BUF)` now run
`after-change-functions` with `(PT PT 0)` and no before-change half;
`terpri` with ENSURE that does insert runs both, as any print does.

Expectations: `tests/parity_read_function_stream.rs`,
`tests/parity_reader_hash_dispatch_31.rs`, `tests/parity_print_change_hooks.rs`.

### Not followed, and why

- A standalone `#^^[…]` (outside a char-table) is an error here: elisprs
  keeps sub-char-tables inside their char-table, not as heap objects. A
  sub-char-table at a slot of the wrong depth or first character is an
  error for the same reason, where Emacs reads whatever was written.
- A `#^[…]` literal whose ASCII slot disagrees with its tree: Emacs looks
  ASCII characters up in that slot, elisprs in the tree.
- `\N{NAME}` with a Unicode character name (not `U+X`): `char-from-name`
  and its name table are not ported (`(unsupported character name …)`).

## Round 48 — the window tree, window.el, `kill-buffer`'s hooks, the faces of batch Emacs

**Oracle: GNU Emacs 31.1**, each form in a fresh `emacs -Q --batch -l
scripts/fuzz/drive.el`. Closed from round 45's open list: window
splitting and deletion, `recenter`, `pop-to-buffer` / `display-buffer`,
and `face-list` completeness.

### R48-A. ✅ FIXED — window.c's window tree; window.el verbatim

`split-window`, `delete-window`, `delete-other-windows` and
`display-buffer` were void and the window "tree" was one leaf.
`src/window.rs` now keeps window.c's tree: live windows and internal
windows with vertical or horizontal combinations, `parent` / `next` /
`prev` chains (the root window's `next` is the minibuffer window), pixel
and character geometry, normal sizes, new-total / new-pixel / new-normal
slots and combination limits. Ported: the tree accessors,
`window-pixel-*`, `window-total-*` with ROUND, `window-normal-size`,
`set-window-new-*`, `window-body-*` (mode, header and tab lines; the
border column of a window that is not rightmost; margins),
`window-resize-apply`, `window-resize-apply-total` (which puts the root
window below the frame's menu bar line, as batch Emacs does on the first
split), `split-window-internal` (REFER included), `delete-window-internal`
with `recombine_windows`, `delete-other-windows-internal`, `window-list`,
`window-list-1`, `next-window` / `previous-window` and `get-buffer-window`
over `window_list` / `candidate_window_p`, `frame-first-window`, and
`current-window-configuration` / `set-window-configuration` saving and
restoring the whole tree, then resizing the frame's windows as
`adjust_frame_size` does (the root window 23 lines below the menu bar
line, through window.el's `window--resize-root-window` when it has
children). Also: `set-window-margins`, `recenter` (the initial frame's
branch), `window-at`, `coordinates-in-window-p`, the terminal frame's
geometry (`frame-pixel-*`, `frame-text-*`, dividers, borders,
`select-frame`, `make-frame-visible` …), `window-scroll-functions` run by
`set_window_buffer` for a split and `set-window-buffer`, and window.c's
variables (`src/lisp/window-c.el`).

window.el is loaded verbatim (`src/lisp/window.el`), so the splitting,
resizing, balancing and display-buffer machinery is Emacs's own; frame.el's
`framep-on-display`, `frame-edges` and `display-graphic-p` are added to
`src/lisp/window-31.el`.

```text
form                                       Emacs 31.1 / now              was
(let ((w (split-window))) (list (window-edges) (window-edges w)))
                                           ((0 1 80 13) (0 13 80 25))    void-function
(progn (split-window) (save-window-excursion (delete-other-windows)) (mapcar #'window-edges (window-list)))
                                           ((0 1 80 13) (0 13 80 24))    void-function
(display-buffer (get-buffer-create "d"))   #<window 4 on d>              void-function
```

### R48-B. ✅ FIXED — `kill-buffer` runs its hooks

`kill-buffer-query-functions` and `kill-buffer-hook` did not exist and
killing a buffer ran no Lisp. buffer.c's `Fkill_buffer` is followed: with
the buffer current the query functions may refuse (nil is returned), the
hook runs, a buffer made with INHIBIT-BUFFER-HOOKS (`get-buffer-create`,
`generate-new-buffer`) runs neither, and window.el's
`replace-buffer-in-windows` gives the buffer's windows other buffers
(so a window with a previous buffer gets it back, a dedicated window is
deleted). subr.el's `process-kill-buffer-query-function` is the default
query function and `with-temp-buffer` is subr.el's verbatim (INHIBIT-
BUFFER-HOOKS, no kill of a buffer already gone); `get-buffer-process`
answers nil.

### R48-C. ✅ FIXED — the faces of batch Emacs

`face-list` held 7 faces. `src/lisp/faces-31.el` holds the `defface` forms
of all 186 faces of `emacs -Q --batch`, verbatim from faces.el and the
other preloaded libraries, in face-id order (generated with the oracle
from `(reverse (face-list))` and each face's `symbol-file`), so
`face-list`, `facep` and the faces' specs and documentation match.
faces.el's `face-documentation` and xfaces.c's `face-font` (`"tty"` on
the terminal frame) are added.

Expectations: `tests/parity_window_tree.rs`, `tests/parity_display_buffer.rs`,
`tests/parity_window_display_state.rs`, `tests/parity_window_hooks.rs`,
`tests/parity_kill_buffer_hooks.rs`, `tests/parity_face_list.rs`.

### Not followed, and why

- `vmotion` (for `recenter` and `delete-other-windows-internal`'s window
  start) counts logical lines; Emacs counts screen lines, so a line
  wider than the window counts once here.
- `window-text-pixel-size` (xdisp.c's iterator) is not ported, so
  `fit-window-to-buffer` and `buffer-text-pixel-size` are void.
- `kill-buffer-hook`'s default value in Emacs holds
  `uniquify-kill-buffer-function` and `vc-kill-buffer-hook` (uniquify.el,
  vc-hooks.el); here it is nil.
- `run-window-scroll-functions` and `run-window-configuration-change-hook`
  are Lisp ports, not subrs.
- `set_window_buffer` does not bump `buffer-display-count` or set
  `buffer-display-time`; positions saved in a window configuration are
  numbers, not markers, so they do not move with later edits.

### Still open after round 48

- `current-bidi-paragraph-direction` and the rest of characters.el's
  category data (Unicode property and charset tables).
- `\N{NAME}` with a character name, a standalone `#^^[…]`.
- The open items of round 46 (child environment order, `shell-file-name`,
  `call-process` INFILE / DISPLAY / signals, `file-truename`).

## Round 49 — files.el's truenames and deletion, the file attribute primitives, `call-process` INFILE, `shell-file-name`

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, each form wrapped in
`(condition-case e FORM (error e))`, over the same symbolic-link fixture).
Starts from round 46's open items.

### R49-A. ✅ FIXED — `file-truename`, `file-chase-links`, file name handlers

`file-truename` and `file-chase-links` were void. src/lisp/files-31.el loads
files.el's `file-truename`, `file-chase-links`, `delete-file`,
`delete-directory`, `file-name-non-special` and the `file-attribute-*`
accessors verbatim, after fileio.c's `find-file-name-handler` and
`unhandled-file-name-directory`, ported. `delete-file` and `delete-directory`
are therefore files.el's over the primitives `delete-file-internal` and
`delete-directory-internal`.

### R49-B. ✅ FIXED — the file attribute and link primitives

New subrs, each expanding its file name arguments against
`default-directory` as fileio.c does: dired.c's `file-attributes` (`lstat`;
TYPE is t, the link target or nil; UID / GID as names for a non-`integer`
ID-FORMAT; times as `(HIGH LOW USEC PSEC)`), `file-modes`, `set-file-modes`,
`file-newer-than-file-p`, `file-accessible-directory-p`,
`make-symbolic-link`, `add-name-to-file`. The predicates (`file-exists-p`,
`file-directory-p`, `file-regular-p`, `file-readable-p`, `file-writable-p`,
`file-executable-p`, `file-symlink-p`) now expand a relative name against
`default-directory` instead of elisprs's working directory. editfns.c's
`user-login-name` (with its `CONS_TO_INTEGER` UID decoding),
`user-real-login-name`, `user-uid` and `user-real-uid` are ported for the
UID / GID names.

### R49-C. ✅ FIXED — `call-process` INFILE and signals, `shell-file-name`

`call-process` ignored INFILE; it is now the child's standard input
(`/dev/null` when nil), opened after the DESTINATION and
`default-directory` checks, in callproc.c's order. A child killed by a
signal answered -1; it answers `strsignal`'s description. `shell-file-name`
(`$SHELL`, else `/bin/sh`, set per run) and `shell-command-switch` (`"-c"`)
are defined, and `shell-command-to-string` runs `(call-process
shell-file-name nil t nil shell-command-switch COMMAND)`.

```text
form                                                          Emacs 31.1 / now
(file-truename "d/link/f")                                    "DIR/d/real/f"
(file-chase-links "d/link")                                   "d/real"
(car (file-attributes "d/link"))                              "real"
(with-temp-buffer (list (call-process "cat" "in.txt" t)       (0 "hi\n")
  (buffer-string)))
(call-process "sh" nil nil nil "-c" "kill -9 $$")             "Killed: 9"   (macOS strsignal)
(shell-command-to-string "echo $0")  ; SHELL=/bin/zsh         "/bin/zsh\n"
```

Expectations: `tests/parity_file_truename.rs`,
`tests/parity_call_process_destination.rs`.

### Still open after round 49

- `call-process` DISPLAY is accepted and not acted on (batch Emacs has no
  redisplay to run).
- The child's environment order (round 46).
- `cl-defsubst` defined the function without the inlining compiler macro
  (R29-E); it has it since Round 54.
- The file primitives do not dispatch through `file-name-handler-alist`;
  only the files.el functions above do.

## Round 50 — `current-bidi-paragraph-direction`

**Oracle: GNU Emacs 31.1**, each form in a fresh `emacs -Q --batch -l
scripts/fuzz/drive.el`. Closed from round 45's open list.

### R50-A. ✅ FIXED — the paragraph direction is bidi.c's

`current-bidi-paragraph-direction` was void (indent.el's
`indent-rigidly-left-to-tab-stop` and friends call it). `src/bidi.rs`
ports xdisp.c's function over bidi.c's `bidi_paragraph_init`: point's
paragraph is found with `bidi_find_paragraph_start` (the buffer's
`bidi-paragraph-start-re`, else `^\(\f\|[ \t]*\)$`), its direction is that
of its first strong character with isolates skipped
(`find_first_strong_char`, stopping at a paragraph separator), a paragraph
with none takes the previous paragraph's direction, and
`bidi-paragraph-direction`, `bidi-display-reordering` and trailing
whitespace at point are honoured. The `bidi-class` of every character is
`src/bidi_data.rs`, generated from the oracle by
`scripts/gen/bidi-data.el`; `scripts/gen/faces-31.el` regenerates round
48's `src/lisp/faces-31.el`.

```text
buffer, point                     Emacs 31.1 / now    was
"abc\n\n...\n\nמ", point-max      right-to-left       void-function
"⁧abc⁩ مرحبا"           right-to-left       void-function
"ש\n\nabc\n\n12", on "12"         left-to-right       void-function
```

Expectations: `tests/parity_bidi_paragraph_direction.rs`.

### Not followed, and why

- Display properties and overlays are not consulted (`bidi_fetch_char`
  reads them while displaying).
- The `enable-multibyte-characters` branch is not checked in a unibyte buffer,
  which `set-buffer-multibyte` can make since round 57.
- `get-char-code-property` is void; the `bidi-class` table is not exposed
  through it.

### Still open after round 50

- The rest of characters.el's category data (charset tables).
- `fit-window-to-buffer` (`window-text-pixel-size`), `\N{NAME}`, a
  standalone `#^^[…]`, and the open items of round 49.

## Round 51 — the Lisp major modes, the preloaded features, `funcall` of a macro

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, each form wrapped in
`(condition-case e (prin1 FORM) (error (princ "ERR:") (prin1 e)))`).

### R51-A. ✅ FIXED — prog-mode, lisp-data-mode, emacs-lisp-mode, lisp-interaction-mode

`(emacs-lisp-mode)` was `void-function`, and `major-mode` in the initial
buffer was `fundamental-mode` (only its syntax table was modeled). loadup.el's
own files are now prelude segments, verbatim: `easymenu.el`, `prog-mode.el`,
`lisp-mode.el`, `elisp-mode.el`, preceded by
`src/lisp/lisp-modes-deps-31.el` — the definitions they read while loading
(`menu-bar-separator`, `require-final-newline`, `mode-require-final-newline`,
`auto-mode-alist`, `completion-table-dynamic`, `font-lock-defaults`,
syntax.el's `syntax-propertize-rules`, easy-mmode.el's
`define-globalized-minor-mode`, startup.el's `initial-major-mode`). The last
segment is startup.el's own step that runs `initial-major-mode` in
`*scratch*`. subr.el's progress reporters (which `indent-region` uses) are
added to `src/lisp/subr-31.el`.

```text
form                                                         Emacs 31.1 / now                   was
(list major-mode mode-name)                                  (lisp-interaction-mode             (fundamental-mode nil)
                                                              "Lisp Interaction")
(with-temp-buffer (emacs-lisp-mode) comment-start)           ";"                                void-function emacs-lisp-mode
(with-temp-buffer (emacs-lisp-mode) (insert "(defun f ()\n(+ 1\n2))")
  (indent-region (point-min) (point-max)) (buffer-string))   "(defun f ()\n  (+ 1\n     2))"     void-function emacs-lisp-mode
(get 'emacs-lisp-mode 'derived-mode-parent)                  lisp-data-mode                     nil
```

### R51-B. ✅ FIXED — `features` is batch Emacs's

`features` held twelve entries, so `(require 'cl-generic)`,
`(require 'macroexp)`, `(require 'easymenu)`, `(require 'simple)` … — no-ops in
Emacs, which dumps those libraries — looked for a file and signalled
`file-missing`. It now starts as the list `emacs -Q --batch --eval
'(prin1 features)'` reports, in that order, followed by the libraries
elisprs implements natively (`cl-lib`, `cl-macs`, `subr-x`, `pcase`, `rx`, …),
which stay provided because there is no file for `require` to load.

### R51-C. ✅ FIXED — `setq-local` before its first use; `save-match-data`

`setq-local` was defined after `run-mode-hooks` and `activate-mark` in the
prelude, so their `setq-local` compiled as a function call: any mode with a
`syntax-propertize-function` failed in `run-mode-hooks` with `(error "macro
called as a function …")`. subr.el's
`setq-local` (which expands to `(setq VAR (prog1 VAL (make-local-variable
'VAR)))` and signals `wrong-number-of-arguments` on an odd count) and
`save-match-data` (an uninterned `saved-match-data`) are now verbatim and
defined before any use.

### R51-D. ✅ FIXED — `funcall` of a macro is `invalid-function`

eval.c's `funcall_general` signals `(invalid-function ORIGINAL-FUN)` for a
macro. elisprs signalled `(error "macro called as a function …")`, reported
`(invalid-function (macro . #[…]))` after resolving the symbol, and
`void-function` for a compiler intrinsic (`when`, `lambda`).

```text
form                                       Emacs 31.1 / now            was
(funcall 'push 1 2)                        (invalid-function push)     (error "macro called as a function …")
(mapcar 'when '(1))                        (invalid-function when)     (void-function when)
```

### R51-E. ✅ FIXED — `buffer-local-variables`, `sleep-for`, subr.el aliases

`buffer-local-variables` was void. It reports buffer.c's order: the per-buffer
slots in `struct buffer` order (measured from the oracle), then the Lisp
locals oldest first — buffer locals now keep their binding order
(`IndexMap`). `sleep-for` (dispnew.c) is a subr. subr.el's `rplaca`,
`rplacd`, `store-match-data`, `indent-to-column`, `backward-delete-char`,
`chmod`, `mkdir` and `user-original-login-name` aliases are defined.

### R51-F. ✅ FIXED — a dotted call form signals when it runs

`(car 1 . 2)` was rejected by the compiler ("malformed call form"), an error no
`condition-case` could catch that took the whole top-level form with it.
eval.c `eval_sub` looks the head up first and then signals on the final cdr,
both only when the form runs, so the form is now lowered to that signal:
`(void-function HEAD)` for an undefined head, else
`(wrong-type-argument listp TAIL)`. An unreached one is inert.

### R51-G. ✅ FIXED — `load` binds `lexical-binding` to the file's cookie

`lexical-binding` was nil under every file. `load` and `elisp FILE` now bind it
as lread.c does: t for a `-*- lexical-binding: VALUE -*-` cookie on the first
line (the second after `#!`) whose VALUE is not `nil`, else nil. In
`*scratch*` the binding is `lisp-interaction-mode`'s local. `defcustom` is
custom.el 31.1's, which no longer puts a `""` docstring in the STANDARD
lambda, so a lexical file stores `((funcall #'#[nil (5) (t)]))`.

Expectations: `tests/parity_lisp_modes_and_features.rs`.

### Not followed, and why

- A macro defined *after* a function that uses it: Emacs's interpreter expands
  the call when it runs (`(defun f () (m))` then `(defmacro m …)` makes `(f)`
  work); elisprs compiles the body at definition time, as the byte-compiler
  would, so the call signals `(invalid-function m)`.
- `macroexpand` of `defun`, `defmacro`, `save-current-buffer`, `pcase`,
  `if-let`, `setf` shows elisprs's own lowering, not subr.el's / gv.el's.
- Unibyte strings and raw bytes (`"\200"`, `"\M-a"`, `string-to-multibyte`,
  `encode-coding-string`). ✅ FIXED in round 57.
- `print-unreadable-function` is not consulted; variable watchers
  (`add-variable-watcher`) are void.
- ERT is elisprs's own runner, not ert.el: `ert-run-tests-batch` takes no
  SELECTOR and prints its own summary instead of ert.el's report.
- A macro used before its definition in the same file still compiles as a call
  (see above); `(when . 1)` in a loaded file is an eager-expansion load error
  in Emacs and a runtime signal here.

## Round 52 — `CHECK_SYMBOL` in the variable primitives, buffer.c lookups

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, each form wrapped in
`(condition-case e FORM (error e))`).

### R52-A. ✅ FIXED — a non-symbol is `(wrong-type-argument symbolp OBJECT)`

data.c checks the SYMBOL argument of every variable primitive with
`CHECK_SYMBOL`. elisprs answered `(error "not a symbol")` from `symbol-value`,
`default-value`, `default-toplevel-value` and `buffer-local-value`;
`(NAME "not a symbol")` from `makunbound`, `set-default`,
`make-local-variable`, `make-variable-buffer-local` and `defvaralias`; nil
from `boundp` and `default-boundp`; and `kill-local-variable` returned its
argument. nil and t still count as symbols (`(makunbound nil)` is
`(setting-constant nil)`, `(kill-local-variable t)` is t).

### R52-B. ✅ FIXED — `find-buffer`, `get-file-buffer`, `delete-all-overlays`, `vector-or-char-table-p`

Void before; now buffer.c's and data.c's, in `src/lisp/editfns-c.el`:
`find-buffer` compares with `equal` in `buffer-list` order (and signals from
`buffer-local-value` in the first buffer without the variable),
`get-file-buffer` expands FILENAME before comparing, `delete-all-overlays`
detaches every overlay regardless of narrowing.

Expectations: `tests/parity_symbol_checks_and_buffer_lookups.rs`.

### Not followed, and why

- `overlay-lists`: its order is that of Emacs's overlay interval tree, which
  elisprs does not have.

## Round 53 — error data objects, generator.el, malformed `let` bindings, `cl-macrolet`

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, lexical binding, after
`(require 'cl-lib)` and `(require 'generator)`, each form printed with `%S`).
Found by `scripts/fuzz_parity.sh` (seeds 1–9, `-n 2000`) and two hand-written
corpora of everyday forms run through the same harness with `-c`.

### R53-A. ✅ FIXED — a type error's data is the signalled object

Most `wrong-type-argument` sites rendered the offending value into the message
and re-read it into the condition's data. With `print-length` bound to 0 at the
signal, `(car (record 'fzr 1))` answered `(wrong-type-argument listp #s(\...))`
where Emacs has the record itself; the re-read copy was also never `eq` to the
original. Every such site now goes through `signal_wrong_type`, which carries
the object.

### R53-B. ✅ FIXED — `subr-arity`, `primitive-function-p`, `atan`, `seq-empty-p`, `kill-buffer`

- `subr-arity` was `func-arity`: a special form's subr answered `(2 . many)`
  instead of `(2 . unevalled)`, and a symbol was accepted where data.c's
  `CHECK_SUBR` signals `(wrong-type-argument subrp car)`.
- `primitive-function-p`, `subr-primitive-p`, `native-comp-function-p`,
  `subr-native-elisp-p` and `native-comp-available-p` were void.
- `(atan Y nil)` signalled `numberp`; floatfns.c takes the one-argument branch.
- `(seq-empty-p '(1 . 2))` signalled `listp`; seq.el's list method is `null`.
- `(kill-buffer "no-such")` answered nil where `Fkill_buffer` calls `nsberror`;
  a non-string non-buffer now fails `CHECK_STRING`.

### R53-C. ✅ FIXED — a malformed `let` binding signals when it is reached

`(let ((x 1 2)) x)` answered 1; `Flet`/`FletX` signal
`(error "`let' bindings can have only one value-form" x 1 2)`, and
`(let ((x . 1)) x)` / `(let (1) 2)` are `(wrong-type-argument listp 1)`. These
were compile-time errors that escaped every `condition-case`; the binding's init
is now compiled as the signal, so it fires in binding order after the earlier
inits ran.

### R53-D. ✅ FIXED — generator.el is bundled

`iter-defun`, `iter-lambda`, `iter-next`, `iter-yield-from`, `iter-do` and the
`cl-loop` `iter-by` clause come from the verbatim `generator.el`. Three things
it needed: font-lock.el's `font-lock-add-keywords` (the MODE branch, called at
load time through `eval-after-load 'elisp-mode`) with `font-lock-remove-keywords`
and their alists; alloc.c's `make-finalizer` (a `finalizer` object that holds
its function — elisprs has no collector, so it is never called, as in a session
that never collects it); and cl-macs.el's `cl-macrolet`, ported verbatim. The
old one walked BODY substituting local macro calls, so a call another macro's
expansion produced — `iter-yield` inside `iter-yield-from` — stayed unexpanded.
It now expands BODY under `macroexpand-all-environment`, as upstream.

Expectations: `tests/parity_error_data_generators_and_let_bindings.rs`.

### R53-E. ✅ FIXED — `file-size-human-readable`

files.el's `file-size-human-readable` and `file-size-human-readable-iec`,
verbatim in `src/lisp/files-31.el`.

### Not followed, and why

- EIEIO: done in Round 54.
- `where-is-internal` with a single KEYMAP searches only it; keymap.c adds
  `current_global_map`, and nil means `current-active-maps`, which is void.
  elisprs's global map also lacks bindings batch Emacs has (`C-k`).
- `event-basic-type` on a symbol reads the `event-symbol-elements` cache, which
  batch Emacs has for every symbol its startup parsed; elisprs parses on
  demand, so `(event-basic-type 'M-f2)` is `f2` here and nil there.
- `(progn (require 'generator) (iter-defun ...))` nested inside another form
  compiles the `iter-defun` call before `require` runs; Emacs's `eval` expands
  it when reached. A top-level `progn` is spliced and works.
- Raw-byte characters (`(string #x3fffff)`), `json-serialize`'s unibyte result,
  `encode-coding-string` and `string-limit` with a coding system all need
  unibyte strings. ✅ FIXED in round 57.

## Round 54 — cl-generic.el, EIEIO and gv.el from upstream, `handler-bind`, batch helpers

**Oracle: GNU Emacs 31.1** (`emacs -Q --batch -l FILE`, lexical binding). Found
with hand-written programs of the kind batch scripts contain (object systems,
file walks, subprocess filters, timers), each form printed with `%S`.

### R54-A. ✅ FIXED — generics, structs, places and EIEIO are the upstream files

`gv.el`, `inline.el`, `cl-macs.el`, `cl-preloaded.el`, `cl-generic.el` and
`map.el` are now prelude segments, verbatim; `eieio`, `eieio-core`,
`eieio-base`, `cl-print` and `pp` are bundled libraries. The core prelude's
smaller `setf`, `cl-flet`, `cl-defstruct` and `cl-defgeneric` only bootstrap
them. What that changed:

- a method on a struct did not apply to structs that `:include` it, and
  `&context` specializers and `(setf F)` methods were errors;
- `defclass`, `make-instance`, `oref`, `with-slots` and slot types were absent;
- `type-of` an EIEIO object answers its class name;
- `cl-defsubst` has its compiler macro, so a `cl-defstruct` constructor call is
  inlined as upstream (R29-E and the note in Round 41);
- `cl-symbol-macrolet` renames a rebound variable; it substituted into the
  argument list of a `lambda`, which then failed to compile.

`cl-redefine.el` is the one file assembled by hand: the structs the core
prelude makes before cl-preloaded.el exists, defined again over the real
classes. Expectations: `tests/parity_generics_and_eieio.rs`.

### R54-B. ✅ FIXED — `pcase` runs its patterns in order

Every variable of a pattern was bound before any test ran, so in
`` `(,(or `(,var ,exp) (and (pred symbolp) var (let exp var))) . ,tl) `` the
second alternative's bindings overwrote the first's, a `guard` before a binder
saw the wrong variable, and an `app` function ran twice. A pattern now compiles
to steps that `and` chains left to right. A float, a bare `nil` and an unknown
head are pcase.el's errors. pcase.el itself is not loaded: its decision-tree
compiler, interpreted, tripled startup. Expectations:
`tests/parity_pcase_sequencing.rs`.

### R54-C. ✅ FIXED — `handler-bind`, and a `(:documentation FORM)` body

`handler-bind-1` keeps its handlers on the same stack as `condition-case` and
runs them at the signal, before anything unwinds, with the handlers above it
muted, as `signal_or_quit` does. `(funcall #'F ...)` is expanded to `(F ...)`,
as macroexp.el does, an alias of a special form (`cl-locally`) is one, and
`elisp -e` evaluates like `emacs --eval`, expanding a call when it is reached.
A `lambda` or `defun` body that starts with `(:documentation FORM)` evaluates
FORM for its docstring.

### R54-D. ✅ FIXED — functions batch scripts call that were void

`src/lisp/batch-31.el` and additions to `src/lisp/subr-31.el`: `make-temp-file`,
`with-temp-file`, `append-to-file`, `directory-files-recursively`,
`file-expand-wildcards`, `copy-directory`, `locate-dominating-file`, the
symbolic file modes, `load-file`, `cd`, `file-name-completion`,
`call-process-region`, `shell-command-on-region`, `call-interactively`,
`called-interactively-p` (it was always nil), `global-set-key` and its
relatives, `setopt`, `customize-set-variable`, `text-mode`, `sit-for`, and tty
colors. `xml`, `color`, `benchmark`, `wid-edit` and `tty-colors` are bundled.
`sleep-for` runs the timers that come due. `(directory-files DIR nil nil nil
COUNT)` was an arity error and `(write-region nil nil FILE)` a type error.
Expectations: `tests/parity_batch_helpers.rs`.

### Not followed, and why

- `make-process`, `start-process` and `accept-process-output` need asynchronous
  processes; `make-thread` and `make-mutex` need coroutines.
- `encode-coding-string` and `decode-coding-string`. ✅ FIXED in round 57.
- `byte-compile` is void: elisprs has no byte-code object to answer.
- `(documentation 'car)` is nil: the C primitives' docstrings are not included.
- `called-interactively-p` inside a `condition-case` or `unwind-protect` body is
  nil: those bodies run as closures of their own, one frame down.

## Round 55 — `require` finds the libraries scripts use

**Oracle: GNU Emacs 31.1.** Found by asking for each library a batch program
commonly requires and running its main functions.

### R55-A. ✅ FIXED — the libraries themselves

`(require 'ring)`, `dom`, `calendar`, `thingatpt` and most others signalled
`file-missing`, also where the prelude had some of their functions. They are
bundled verbatim now (`src/bundled.rs` lists them), with the autoloads Emacs has
for them. thingatpt.el's `url`, `filename`, `email` and `string` things come with
it. Expectations: `tests/parity_required_libraries.rs`.

### R55-B. ✅ FIXED — what they needed

- `define-key` and `lookup-key` did not look inside a menu item for its keymap,
  so `[menu-bar x y]` under `("Name" . KEYMAP)` was "starts with non-prefix
  key"; `:filter` was ignored.
- `dlet` was a plain `let`, so code run by `eval` in its body saw void
  variables.
- `minibuffer-local-map` and the completion maps, `keymap-read-only-bind`,
  `make-mode-line-mouse-map`, `set-buffer-multibyte`, `url-parse-query-string`,
  `url-build-query-string`, `url-insert-entities-in-string` and
  `add-to-invisibility-spec` were void.

### Not followed, and why

- url.el, bindat.el, puny.el's encoder and the mail parsers needed unibyte
  strings and coding systems, which round 57 added; they are not bundled.
- comint.el, shell.el and pcomplete.el need buffer-local advice places
  (`(add-function :around (local 'VAR) ...)`).
- `ansi-color-apply` needs `face-foreground`: faces have no attributes here.
- `ert-run-test` and the other ert.el entry points: the core prelude's `ert` is
  a smaller one.
- A macro defined after the form that uses it was compiled is
  `invalid-function` when the call is reached; Emacs's interpreter expands it
  then.
- A call or binding list that is a circular `#1=` structure: the compiler
  allocates without bound. Emacs loops forever on most of them, but reads
  `#1=[a #1#]` as a constant.

## Round 56 — a warm cache lost what macro expansion did

### R56-A. ✅ FIXED — expansion effects on a cache hit

`load` expands a form and then evaluates the expansion, and expanding can change
the interpreter: `cl-defstruct` registers its class and declares
`cl-struct-NAME-tags` special, `eval-and-compile` defines functions, a user's
macro may `push` onto a list. The bytecode cache kept only the compiled
expansions, so a second run of such a file started without those changes:
`Unknown specializer circle`, `(void-variable cl-struct-hfu-doc-tags)`.

The heap now journals writes while a form is being expanded (`src/effects.rs`).
Special declarations, variables left holding a number, boolean or nil, and match
data are stored with the form and applied on a hit. A form whose expansion
changed anything else is read and expanded again on a hit, at its place among the
others. Tests: `tests/cache_expansion_effects.rs`.

### R56-B. ✅ FIXED — `fuzz/corpus/compile` was missing from the repository

`tests/fuzz_smoke.rs` replays it. A `compile` pattern in a global ignore file had
kept the seeds out.

### Not followed, and why

- A text property that an expander puts on an existing string, and a file or
  process an expander creates, are not journalled: a hit does not repeat them.
- `(let ((n 0)) (defmacro m () n))`: the macro does not capture `n`, cold or
  warm.

## Round 57 — unibyte strings, coding systems, file text

**Oracle: GNU Emacs 31.1.**

### R57-A. ✅ FIXED — a byte was the Latin-1 character of its code

A string is a Rust `String` and had no way to hold a raw byte, so `"\377"` was
`"ÿ"`: `(string-bytes "\377")` answered 2, `(multibyte-string-p "\377")` t,
`(equal "\351" "é")` t, and `base64-decode-string`, `json-serialize` and
`url-unhex-string` returned Latin-1 text instead of bytes.

`src/chars.rs` gives the bytes two blocks of private-use code points: one for a
byte of a unibyte string, one for an eight-bit character (`#x3FFF80`-`#x3FFFFF`)
of a multibyte string. `new_string` turns the first into the second when a string
also has a multibyte character. The reader, the printer, regexps, `aset`,
`concat`, string comparison, buffers (`set-buffer-multibyte`), digests, base64,
URL and JSON functions, and process output follow that.
Tests: `tests/parity_unibyte_strings.rs`.

### R57-B. ✅ FIXED — coding systems converted nothing

`encode-coding-string`, `decode-coding-string`, their region forms,
`detect-coding-string`, `coding-system-get` and the rest of that family were
void. `src/coding.rs` ports coding.c for the UTF-8 and UTF-16 families, raw text,
and the one-byte charsets, with end-of-line conversion and detection.
`src/charset_data.rs` and `src/lisp/coding-data.el` are generated from Emacs
(`scripts/gen/charset-data.el`, `scripts/gen/coding-data.el`).
Tests: `tests/parity_coding_systems.rs`.

### R57-C. ✅ FIXED — arguments of `insert-file-contents` and `write-region`

`insert-file-contents` ignored VISIT, BEG, END and REPLACE, always answered the
whole file, and signalled an error for a file that is not UTF-8. `write-region`
ignored VISIT and MUSTBENEW, and appended when APPEND was an offset. Both now
take them, run their hooks, and choose the coding system as Emacs does (`coding:`
tags, `auto-coding-alist`, `file-coding-system-alist`). `visited-file-modtime`
and `verify-visited-file-modtime` follow the file.

### R57-D. ✅ FIXED — the end of a batch run

- An uncaught error exited 1. Emacs exits 255.
- `kill-emacs-hook` ran only for an explicit `kill-emacs`, not at the end of the
  script or after an error.
- An error defined with `define-error` showed its data as one string:
  `My error: "(\"a\" 2)"` for `My error: "a", 2`; `No catch for tag` likewise.

Tests: `tests/parity_batch_exit.rs`.

### R57-E. ✅ FIXED — abbrev tables were lost on a warm run

An abbrev table is an obarray, which the heap image of the script cache replaced
by a placeholder symbol, so from the second run on `(emacs-lisp-mode)` signalled
`(wrong-type-argument obarrayp --unexpected-runtime-obj--)`. The image carries
obarrays now. Test: `tests/cache_heap_image.rs`.

### R57-F. ✅ FIXED — `(format "%s" BUFFER)`

`%s` and `princ` of a live buffer printed `#<buffer NAME>`; Emacs prints the name.

### Not followed, and why

- A string that holds only ASCII has no multibyte flag: it counts as unibyte.
  Emacs distinguishes them, so `(multibyte-string-p (string-to-multibyte "a"))`
  is t there and nil here.
- ISO-2022, Shift-JIS, Big5, the other East Asian systems and UTF-7 signal
  `Coding system not supported`: they need charset.c's multi-byte maps. Detection
  does not consider them.
- Characters above `#x10FFFF` that are not raw bytes cannot be held.
- The message of an uncaught error keeps its `error: ` prefix, and the backtrace
  Emacs prints after it is not produced.
