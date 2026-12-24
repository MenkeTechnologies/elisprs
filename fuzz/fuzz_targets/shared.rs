//! What every fuzz target needs: the link stub the AOT path leaves behind, the
//! stack an elisp evaluation owes, and the input decoder the `eval` target uses.
//!
//! Included with `#[path = "shared.rs"] mod shared;` rather than pulled from a
//! library, because the `#[no_mangle]` stubs below have to be emitted into the
//! target's *own* object file to be seen by the linker.

// ── the AOT link stubs ───────────────────────────────────────────────────
//
// fusevm's `fusevm_aot_run_embedded` declares three symbols an AOT object
// supplies. A normal build never pulls that archive member in, but cargo-fuzz
// builds with `-Ccodegen-units=1`, which puts all of fusevm in one member, so
// the member is pulled in wholesale and the undefined symbols become a link
// error. Reaching any of them means a target called `run_embedded` with no AOT
// object linked in, which has no sane answer — so the entry aborts and the
// chunk is empty.

/// Never called; the signature matches fusevm's declaration.
///
/// # Safety
///
/// Unreachable. A fuzz target has no AOT object linked in.
#[no_mangle]
pub unsafe extern "C" fn fusevm_aot_entry(_vm: *mut std::ffi::c_void) -> i64 {
    unreachable!("a fuzz target has no AOT object linked in");
}

/// The embedded chunk an AOT object would carry. There is none.
#[no_mangle]
#[used]
pub static fusevm_aot_chunk_blob: u8 = 0;

/// Its length: zero, so `run_embedded` reports a corrupt chunk.
#[no_mangle]
#[used]
pub static fusevm_aot_chunk_len: u64 = 0;

/// The longest input a target will look at.
pub const MAX_INPUT: usize = 65_536;

/// The input as elisp source, or `None` when it is not UTF-8 or is too long.
pub fn source(data: &[u8]) -> Option<&str> {
    let src = std::str::from_utf8(data).ok()?;
    (src.len() <= MAX_INPUT).then_some(src)
}

// ── the stack a host owes this library ───────────────────────────────────

type Job = Box<dyn FnOnce() + Send + 'static>;

/// The one worker thread, started on first use, with
/// [`elisprs::INTERP_STACK_BYTES`] of stack. The interpreter is thread-local,
/// so everything an input touches must run on this thread.
fn worker() -> &'static std::sync::mpsc::SyncSender<Job> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::SyncSender<Job>> =
        std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let (jobs, queue) = std::sync::mpsc::sync_channel::<Job>(0);
        std::thread::Builder::new()
            .stack_size(elisprs::INTERP_STACK_BYTES)
            .spawn(move || {
                for job in queue {
                    job();
                }
            })
            .expect("spawn the interpreter worker");
        jobs
    })
}

/// Run `body` on the worker and wait for it, so a crash is attributable to the
/// input libfuzzer last handed over. `body` runs against a fresh host.
pub fn on_interp_stack(body: impl FnOnce() + Send + 'static) {
    let (done, wait) = std::sync::mpsc::sync_channel::<()>(0);
    worker()
        .send(Box::new(move || {
            elisprs::reset_host();
            body();
            let _ = done.send(());
        }))
        .expect("the interpreter worker is gone");
    wait.recv()
        .expect("the interpreter worker died on this input");
}

// ── the form generator ───────────────────────────────────────────────────
//
// A byte string is a good input for the reader and a weak one for the
// evaluator: almost every mutation is a read error, so no builtin runs. The
// `eval` target builds a program instead — fixed call skeletons with the
// fuzzer's bytes as the *arguments*, which is where panics hide (a format
// width, a substring bound, a regexp, a numeric conversion).
//
// No skeleton loops without a literal bound, touches the filesystem, the
// network or a subprocess, so a generated program terminates and a libfuzzer
// timeout is a real finding.

/// How many forms a generated program may hold.
const MAX_FRAGMENTS: usize = 40;

/// Bindings the skeletons below work on.
const PRELUDE: &str = "(setq a 1 b (list 1 2 3) s \"hello\" v (vector 1 2 3) \
     h (make-hash-table :test 'equal) i 0)\n";

/// The call skeletons. `@` is replaced by a string literal built from the
/// fuzzer's bytes; `#` by `(string-to-number "<bytes>")`, so a numeric slot
/// sees every integer, float, hex-ish and garbage spelling the bytes make.
pub const SKELETONS: &[&str] = &[
    // Formatting and printing.
    "(format @ #)",
    "(format @ @ #)",
    "(format @ a b s)",
    "(format-message @ @)",
    "(prin1-to-string (car (read-from-string @)))",
    "(number-to-string #)",
    "(format \"%S\" (read-from-string @))",
    // Reader.
    "(read-from-string @)",
    "(read-from-string @ #)",
    "(read-from-string @ # #)",
    "(car (read-from-string @))",
    // Numbers.
    "(+ # #)",
    "(- # #)",
    "(* # #)",
    "(/ # #)",
    "(% # #)",
    "(mod # #)",
    "(expt # #)",
    "(ash # #)",
    "(logand # #)",
    "(logior # #)",
    "(logxor # #)",
    "(lognot #)",
    "(logcount #)",
    "(truncate # #)",
    "(floor # #)",
    "(ceiling # #)",
    "(round # #)",
    "(ffloor #)",
    "(abs #)",
    "(max # #)",
    "(min # #)",
    "(sqrt #)",
    "(isnan #)",
    "(float #)",
    "(string-to-number @ #)",
    "(random #)",
    // Strings.
    "(substring @ # #)",
    "(substring-no-properties @ # #)",
    "(concat @ @)",
    "(string-trim @ @)",
    "(split-string @ @)",
    "(split-string @ @ t @)",
    "(string-replace @ @ @)",
    "(string-search @ @ #)",
    "(string-prefix-p @ @)",
    "(string-to-list @)",
    "(string-to-char @)",
    "(string-to-multibyte @)",
    "(string-to-unibyte @)",
    "(string-as-unibyte @)",
    "(string-distance @ @)",
    "(string-version-lessp @ @)",
    "(compare-strings @ # # @ # #)",
    "(upcase @)",
    "(capitalize @)",
    "(upcase-initials @)",
    "(char-to-string #)",
    "(string #)",
    "(make-string # ?x)",
    "(truncate-string-to-width @ #)",
    "(string-pad @ #)",
    "(mapconcat #'identity (list @ @) @)",
    "(base64-encode-string @)",
    "(base64-decode-string @)",
    "(md5 @)",
    "(secure-hash 'sha256 @)",
    "(intern @)",
    "(symbol-name (intern @))",
    "(string-width @)",
    "(url-hexify-string @)",
    // Regexps.
    "(string-match @ @)",
    "(string-match @ @ #)",
    "(string-match-p @ @)",
    "(replace-regexp-in-string @ @ @)",
    "(replace-regexp-in-string @ @ @ nil nil # #)",
    "(regexp-quote @)",
    "(regexp-opt (list @ @))",
    "(regexp-opt (list @ @) 'words)",
    "(rx-to-string (list 'seq @))",
    // Sequences.
    "(nth # b)",
    "(nthcdr # b)",
    "(elt v #)",
    "(elt b #)",
    "(aref s #)",
    "(aset v # #)",
    "(make-vector # 0)",
    "(make-list # 0)",
    "(make-bool-vector # t)",
    "(take # b)",
    "(butlast b #)",
    "(last b #)",
    "(seq-subseq v # #)",
    "(seq-take b #)",
    "(seq-drop b #)",
    "(number-sequence # # 1)",
    "(sort (list @ @ @) #'string<)",
    "(sort (list # # #) #'<)",
    "(cl-subseq v # #)",
    "(vconcat v @)",
    "(append b @ nil)",
    "(nreverse (list # # @))",
    "(delete-dups (list @ @ #))",
    // Hash tables and symbols.
    "(puthash @ # h)",
    "(gethash @ h)",
    "(remhash @ h)",
    "(sxhash-equal @)",
    "(make-hash-table :size #)",
    "(set (intern @) #)",
    "(symbol-value (intern @))",
    "(boundp (intern @))",
    "(fboundp (intern @))",
    // Buffers.
    "(with-temp-buffer (insert @) (goto-char #) (buffer-string))",
    "(with-temp-buffer (insert @) (delete-region # #) (buffer-string))",
    "(with-temp-buffer (insert @) (buffer-substring # #))",
    "(with-temp-buffer (insert @) (goto-char (point-min)) (re-search-forward @ nil t) (point))",
    "(with-temp-buffer (insert @) (goto-char (point-max)) (re-search-backward @ nil t) (point))",
    "(with-temp-buffer (insert @) (goto-char (point-min)) (search-forward @ nil t #) (point))",
    "(with-temp-buffer (insert @) (goto-char (point-min)) (forward-line #) (point))",
    "(with-temp-buffer (insert @) (forward-word #) (point))",
    "(with-temp-buffer (insert @) (upcase-region # #) (buffer-string))",
    "(with-temp-buffer (insert @) (char-after #))",
    "(with-temp-buffer (insert @) (move-to-column #) (current-column))",
    "(with-temp-buffer (insert @) (replace-regexp-in-region @ @) (buffer-string))",
    "(with-temp-buffer (insert @) (set-mark #) (region-beginning))",
    "(with-temp-buffer (insert @) (put-text-property # # 'face 'bold) (buffer-string))",
    "(with-temp-buffer (insert @) (make-overlay # #))",
    "(with-temp-buffer (insert @) (narrow-to-region # #) (buffer-string))",
    "(with-temp-buffer (insert @) (insert-char ?x #) (buffer-size))",
    "(with-temp-buffer (insert @) (transpose-regions # # # #) (buffer-string))",
    // Time.
    "(format-time-string @ #)",
    "(decode-time #)",
    "(time-add # #)",
    "(time-convert # 'list)",
    // Control flow, every loop bounded by a literal.
    "(condition-case e (signal (intern @) (list @)) (error (error-message-string e)))",
    "(condition-case e (error @ #) (error (error-message-string e)))",
    "(catch (intern @) (throw (intern @) #))",
    "(dotimes (j 4) (setq a (+ a (length @))))",
    "(let ((n #)) (dotimes (j (min 4 (max 0 n))) (setq a j)))",
    "(let ((x #)) (cond ((integerp x) 1) ((floatp x) 2) (t 3)))",
    "(funcall #'format @ #)",
    "(apply #'+ (list # #))",
    "(mapcar #'1+ (list # #))",
    "(mapcar (lambda (x) (concat x @)) (list @ @))",
    "(cl-loop for x in (list # # #) sum x)",
    "(pcase # (0 'z) ((pred integerp) 'i) (_ 'o))",
    "(cl-incf a #)",
    "(1+ #)",
    "(1- #)",
    "(zerop #)",
    "(eql # #)",
    "(equal @ @)",
    "(string= @ @)",
    "(string< @ @)",
    "(= # #)",
    "(< # #)",
    "(/= # #)",
];

/// One string-literal word from the fuzzer's bytes. `"` and `\` are dropped so
/// the literal cannot end early; every other character, control bytes and
/// non-ASCII included, reaches the builtin as data.
fn string_word(payload: &[u8]) -> String {
    let mut out = String::with_capacity(payload.len() + 2);
    out.push('"');
    for c in String::from_utf8_lossy(payload).chars() {
        if !matches!(c, '"' | '\\') {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// Build a runnable elisp program from the input.
///
/// Read as a sequence of fragments: one byte chooses a skeleton from
/// [`SKELETONS`], one gives the length of its payload, and the payload follows.
/// A truncated fragment ends the program, so the mutator can grow one by
/// appending.
pub fn program(data: &[u8]) -> String {
    let mut out = String::from(PRELUDE);
    let mut rest = data;
    for _ in 0..MAX_FRAGMENTS {
        let [choice, len, payload @ ..] = rest else {
            break;
        };
        let len = (*len as usize).min(payload.len());
        let (payload, tail) = payload.split_at(len);
        rest = tail;

        let skeleton = SKELETONS[*choice as usize % SKELETONS.len()];
        let slots = skeleton.chars().filter(|c| matches!(c, '@' | '#')).count();
        let mut chunks = payload.chunks(payload.len().div_ceil(slots.max(1)).max(1));
        // Each form is wrapped, so one call's error does not end the program
        // and the other fragments still run.
        out.push_str("(condition-case nil ");
        for c in skeleton.chars() {
            match c {
                '@' => out.push_str(&string_word(chunks.next().unwrap_or_default())),
                '#' => {
                    out.push_str("(string-to-number ");
                    out.push_str(&string_word(chunks.next().unwrap_or_default()));
                    out.push(')');
                }
                c => out.push(c),
            }
        }
        out.push_str(" (error nil))\n");
    }
    out
}
