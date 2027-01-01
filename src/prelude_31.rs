//! Emacs 31.1 library segments loaded after the core prelude.
//!
//! Each segment is an upstream file included verbatim (see `src/lisp/`), or a
//! table of `autoload` forms for libraries that [`crate::bundled`] loads on
//! first use.

/// time-date.el, verbatim. Its `format-seconds`, `seconds-to-string`,
/// `date-to-time`, `decoded-time-add` and friends are preloaded here the way
/// the rest of the prelude is.
pub const TIME_DATE: &str = include_str!("lisp/time-date.el");

/// Definitions from Emacs 31.1 `subr.el` and `simple.el` the core prelude lacked,
/// verbatim.
pub const SUBR_31: &str = include_str!("lisp/subr-31.el");

/// fileio.c's `find-file-name-handler`, and files.el's `file-truename`,
/// `file-chase-links` and `file-name-non-special`, verbatim.
pub const FILES_31: &str = include_str!("lisp/files-31.el");

/// Ports of the C primitives of `keymap.c` and `keyboard.c` that read keymaps
/// and event symbols.
pub const KEYMAP_C: &str = include_str!("lisp/keymap-c.el");

/// `textprop.c` queries that combine overlays with text properties.
pub const TEXTPROP_C: &str = include_str!("lisp/textprop-c.el");

/// emacs-lisp/map.el, verbatim.
pub const MAP_31: &str = include_str!("lisp/map.el");

/// editfns.c's fields, minibuf.c's `minibufferp`, character.c's
/// `char-script-table` and keyboard.c's overriding keymaps: the C the editing
/// libraries below call.
pub const EDITFNS_C: &str = include_str!("lisp/editfns-c.el");

/// category.c, and the category data of characters.el.
pub const CATEGORY_C: &str = include_str!("lisp/category-c.el");

/// indent.el, verbatim (preloaded by loadup.el).
pub const INDENT: &str = include_str!("lisp/indent.el");

/// newcomment.el, verbatim (preloaded by loadup.el).
pub const NEWCOMMENT: &str = include_str!("lisp/newcomment.el");

/// textmodes/paragraphs.el, verbatim (preloaded by loadup.el).
pub const PARAGRAPHS: &str = include_str!("lisp/paragraphs.el");

/// textmodes/fill.el, verbatim (preloaded by loadup.el).
pub const FILL: &str = include_str!("lisp/fill.el");

/// simple.el, emacs-lisp/lisp.el and text-mode.el commands the core prelude
/// lacked, verbatim.
pub const SIMPLE_31: &str = include_str!("lisp/simple-31.el");

/// simple.el's undo commands and subr.el's change groups, verbatim.
pub const UNDO_31: &str = include_str!("lisp/undo-31.el");

/// window.c's variables.
pub const WINDOW_C: &str = include_str!("lisp/window-c.el");

/// subr.el, simple.el and frame.el functions over the window model of
/// src/window.rs, verbatim.
pub const WINDOW_31: &str = include_str!("lisp/window-31.el");

/// window.el, verbatim (preloaded by loadup.el).
pub const WINDOW_EL: &str = include_str!("lisp/window.el");

/// emacs-lisp/timer.el, verbatim (preloaded by loadup.el). Timers are made and
/// listed; nothing runs them (there is no command loop to be idle in).
pub const TIMER: &str = include_str!("lisp/timer.el");

/// isearch.el's search core and replace.el's replacement commands, verbatim.
pub const REPLACE_31: &str = include_str!("lisp/replace-31.el");

/// The `;;;###autoload` entries of the bundled libraries. Calling one loads its
/// library through `autoload-do-load`; the rest of a library's functions stay
/// unbound until it is `require`d, as in a stock `emacs -Q`.
pub const AUTOLOADS: &str = r#"
(autoload 'defclass "eieio" nil nil t)
(autoload 'make-instance "eieio" nil nil)
(autoload 'eieio-defclass-autoload "eieio-core" nil nil)
(autoload 'pp "pp" nil nil)
(autoload 'pp-to-string "pp" nil nil)
(autoload 'pp-buffer "pp" nil t)
(autoload 'pp-display-expression "pp" nil nil)
(autoload 'pp-eval-expression "pp" nil t)
(autoload 'pp-macroexpand-expression "pp" nil t)
(autoload 'pp-eval-last-sexp "pp" nil t)
(autoload 'pp-macroexpand-last-sexp "pp" nil t)
(autoload 'pp-emacs-lisp-code "pp" nil nil)
(autoload 'cl-prin1 "cl-print" nil nil)
(autoload 'cl-prin1-to-string "cl-print" nil nil)
(autoload 'cl-print-to-string-with-limit "cl-print" nil nil)
(autoload 'parse-time-string "parse-time" nil nil)
(autoload 'char-fold-to-regexp "char-fold" nil nil)
(autoload 'describe-char-fold-equivalences "char-fold" nil t)
(autoload 'rx "rx" nil nil t)
(autoload 'rx-to-string "rx" nil nil)
(autoload 'rx-let "rx" nil nil t)
(autoload 'rx-let-eval "rx" nil nil t)
(autoload 'rx-define "rx" nil nil t)
(autoload 'benchmark-run "benchmark" nil nil 'macro)
(autoload 'benchmark-run-compiled "benchmark" nil nil 'macro)
(autoload 'benchmark-call "benchmark")
(autoload 'benchmark-progn "benchmark" nil nil 'macro)
(autoload 'color-name-to-rgb "color")
(autoload 'xml-parse-file "xml")
(autoload 'xml-parse-region "xml")
(autoload 'tty-color-alist "tty-colors")
(autoload 'tty-color-define "tty-colors")
(autoload 'tty-color-values "tty-colors")
(autoload 'tty-color-desc "tty-colors")
(autoload 'widget-apply "wid-edit")
(autoload 'widget-convert "wid-edit")
(autoload 'align "align" nil t)
(autoload 'align-current "align" nil t)
(autoload 'align-entire "align" nil t)
(autoload 'align-highlight-rule "align" nil t)
(autoload 'align-newline-and-indent "align" nil t)
(autoload 'align-regexp "align" nil t)
(autoload 'align-unhighlight-rule "align" nil t)
(autoload 'ansi-color-compilation-filter "ansi-color" nil nil)
(autoload 'ansi-color-for-comint-mode-on "ansi-color" nil t)
(autoload 'ansi-color-process-output "ansi-color" nil nil)
(autoload 'auth-source-netrc-parse-all "auth-source" nil nil)
(autoload 'authinfo-mode "auth-source" nil t)
(autoload 'read-passwd "auth-source" nil nil)
(autoload 'calendar "calendar" nil t)
(autoload 'define-derived-mode "derived" nil nil 't)
(autoload 'elp-instrument-function "elp" nil t)
(autoload 'elp-instrument-list "elp" nil t)
(autoload 'elp-instrument-package "elp" nil t)
(autoload 'elp-results "elp" nil t)
(autoload 'epg-check-configuration "epg-config" nil nil)
(autoload 'epg-configuration "epg-config" nil nil)
(autoload 'epg-expand-group "epg-config" nil nil)
(autoload 'epg-find-configuration "epg-config" nil nil)
(autoload 'epg-make-context "epg" nil nil)
(autoload 'ewoc-create "ewoc" nil nil)
(autoload 'format-spec "format-spec" nil nil)
(autoload 'holidays "holidays" nil t)
(autoload 'list-holidays "holidays" nil t)
(autoload 'imenu "imenu" nil t)
(autoload 'imenu-add-menubar-index "imenu" nil t)
(autoload 'imenu-add-to-menubar "imenu" nil t)
(autoload 'define-inline "inline" nil nil 't)
(autoload 'password-in-cache-p "password-cache" nil nil)
(autoload 'make-ring "ring" nil nil)
(autoload 'ring-p "ring" nil nil)
(autoload 'define-skeleton "skeleton" nil nil 't)
(autoload 'skeleton-insert "skeleton" nil nil)
(autoload 'skeleton-pair-insert-maybe "skeleton" nil t)
(autoload 'skeleton-proxy-new "skeleton" nil nil)
(autoload 'delete-duplicate-lines "sort" nil t)
(autoload 'reverse-region "sort" nil t)
(autoload 'sort-columns "sort" nil t)
(autoload 'sort-fields "sort" nil t)
(autoload 'sort-lines "sort" nil t)
(autoload 'sort-numeric-fields "sort" nil t)
(autoload 'sort-pages "sort" nil t)
(autoload 'sort-paragraphs "sort" nil t)
(autoload 'sort-regexp-fields "sort" nil t)
(autoload 'sort-subr "sort" nil nil)
(autoload 'tabify "tabify" nil t)
(autoload 'untabify "tabify" nil t)
(autoload 'prop-match-beginning "text-property-search" nil nil)
(autoload 'prop-match-end "text-property-search" nil nil)
(autoload 'text-property-search-forward "text-property-search" nil nil)
(autoload 'bounds-of-thing-at-mouse "thingatpt" nil nil)
(autoload 'bounds-of-thing-at-point "thingatpt" nil nil)
(autoload 'forward-thing "thingatpt" nil nil)
(autoload 'list-at-point "thingatpt" nil nil)
(autoload 'number-at-point "thingatpt" nil nil)
(autoload 'sexp-at-point "thingatpt" nil nil)
(autoload 'symbol-at-point "thingatpt" nil nil)
(autoload 'thing-at-mouse "thingatpt" nil nil)
(autoload 'thing-at-point "thingatpt" nil nil)
(autoload 'time-stamp "time-stamp" nil t)
(autoload 'time-stamp-toggle-active "time-stamp" nil t)
(autoload 'time-stamp-zone-type-p "time-stamp" nil nil)
(autoload 'trace-function-background "trace" nil t)
(autoload 'trace-function-foreground "trace" nil t)
(autoload 'trace-values "trace" nil nil)
(autoload 'regexp-opt "regexp-opt" nil nil)
(autoload 'regexp-opt-depth "regexp-opt" nil nil)
(autoload 'outline-minor-mode "outline" nil t)
(autoload 'outline-mode "outline" nil t)
(autoload 'outline-search-level "outline" nil nil)
(autoload 'global-so-long-mode "so-long" nil t)
(autoload 'so-long "so-long" nil t)
(autoload 'so-long-commentary "so-long" nil t)
(autoload 'so-long-customize "so-long" nil t)
(autoload 'so-long-enable "so-long" nil t)
(autoload 'so-long-minor-mode "so-long" nil t)
(autoload 'so-long-mode "so-long" nil t)
(autoload 'rx--pcase-macroexpander "rx" nil nil)
(define-symbol-prop 'rx 'pcase-macroexpander 'rx--pcase-macroexpander)
"#;

/// The `defface' forms of every face batch Emacs has, verbatim, in face-id
/// order; loaded before the segments that define faces of their own.
pub const FACES_31: &str = include_str!("lisp/faces-31.el");

/// Definitions from subr.el, files.el, minibuffer.el, font-core.el, startup.el,
/// syntax.el, easy-mmode.el and font-lock.el that the three Lisp-mode libraries
/// below need while they load or run, verbatim.
pub const LISP_MODES_DEPS_31: &str = include_str!("lisp/lisp-modes-deps-31.el");

/// emacs-lisp/easymenu.el, verbatim (preloaded by loadup.el).
pub const EASYMENU: &str = include_str!("lisp/easymenu.el");

/// progmodes/prog-mode.el, verbatim (preloaded by loadup.el).
pub const PROG_MODE: &str = include_str!("lisp/prog-mode.el");

/// emacs-lisp/lisp-mode.el, verbatim (preloaded by loadup.el).
pub const LISP_MODE: &str = include_str!("lisp/lisp-mode.el");

/// progmodes/elisp-mode.el, verbatim (preloaded by loadup.el).
pub const ELISP_MODE: &str = include_str!("lisp/elisp-mode.el");

/// startup.el's `command-line', verbatim: the step that puts `*scratch*' in
/// `initial-major-mode', which is why `emacs -Q --batch' evaluates its forms
/// in a `lisp-interaction-mode' buffer.
pub const STARTUP_SCRATCH: &str = r#"
  ;; If *scratch* exists and init file didn't change its mode, initialize it.
  (if (get-buffer "*scratch*")
      (with-current-buffer "*scratch*"
	(if (eq major-mode 'fundamental-mode)
	    (funcall initial-major-mode))))
"#;

/// emacs-lisp/inline.el, gv.el and cl-macs.el, verbatim: `define-inline`, the
/// generalized places and the cl-lib macros. The core prelude bootstraps with
/// smaller definitions of `setf`, `cl-flet`, `cl-defstruct` and friends; these
/// replace them, and everything loaded later is expanded by them.
pub const INLINE: &str = include_str!("lisp/inline.el");

/// See [`INLINE`].
pub const GV: &str = include_str!("lisp/gv.el");
/// See [`INLINE`].
pub const CL_MACS: &str = include_str!("lisp/cl-macs.el");

/// emacs-lisp/cl-preloaded.el, verbatim: the struct and built-in type classes.
pub const CL_PRELOADED: &str = include_str!("lisp/cl-preloaded.el");

/// The structs the core prelude defined before cl-preloaded.el existed for it,
/// defined again over the real class objects.
pub const CL_REDEFINE: &str = include_str!("lisp/cl-redefine.el");

/// emacs-lisp/cl-generic.el, verbatim.
pub const CL_GENERIC: &str = include_str!("lisp/cl-generic.el");

/// The places and compiler macros declared by accessors of subr.el, cl-lib.el,
/// cl-extra.el, seq.el and simple.el, verbatim.
pub const CL_PLACES_31: &str = include_str!("lisp/cl-places-31.el");

/// Functions and macros batch scripts call that the core prelude lacked: from
/// subr.el, files.el, simple.el, custom.el, cus-edit.el and text-mode.el verbatim, and
/// ports of dired.c, callproc.c and callint.c primitives.
pub const BATCH_31: &str = include_str!("lisp/batch-31.el");

/// The coding systems' plists, generated by `scripts/gen/coding-data.el`.
pub const CODING_DATA: &str = include_str!("lisp/coding-data.el");

/// coding.c's and fileio.c's Lisp-visible side over `src/coding.rs`, and
/// mule.el's functions over it, verbatim.
pub const CODING_31: &str = include_str!("lisp/coding-31.el");

/// Every segment, in load order.
pub const SEGMENTS: [&str; 37] = [
    SUBR_31,
    INLINE,
    GV,
    CL_MACS,
    CL_PRELOADED,
    CL_REDEFINE,
    CL_GENERIC,
    CL_PLACES_31,
    FACES_31,
    TIME_DATE,
    FILES_31,
    KEYMAP_C,
    TEXTPROP_C,
    MAP_31,
    EDITFNS_C,
    CATEGORY_C,
    INDENT,
    NEWCOMMENT,
    PARAGRAPHS,
    FILL,
    UNDO_31,
    WINDOW_C,
    WINDOW_31,
    WINDOW_EL,
    SIMPLE_31,
    TIMER,
    REPLACE_31,
    BATCH_31,
    CODING_DATA,
    CODING_31,
    AUTOLOADS,
    LISP_MODES_DEPS_31,
    EASYMENU,
    PROG_MODE,
    LISP_MODE,
    ELISP_MODE,
    STARTUP_SCRATCH,
];
