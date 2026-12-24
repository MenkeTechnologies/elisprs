//! Emacs Lisp libraries bundled verbatim from the GNU Emacs 31.1 tree.
//!
//! A library here is the unmodified upstream `.el` file. It is not evaluated at
//! startup: `load`/`require` fall back to this table when FILE names no file on
//! `load-path`, which is where Emacs itself finds its own `lisp/` directory
//! (the last `load-path` entry). A user file named like a bundled library
//! therefore shadows it, exactly as it would shadow the stock one.

/// One bundled upstream library.
pub struct Library {
    /// Feature/file stem, e.g. `parse-time`.
    pub name: &'static str,
    /// Directory below Emacs's `lisp/` the file lives in, e.g. `calendar`; empty for a file directly in `lisp/`.
    pub dir: &'static str,
    /// The upstream source, byte for byte.
    pub source: &'static str,
}

/// Every bundled library.
pub const LIBRARIES: &[Library] = &[
    Library {
        name: "align",
        dir: "",
        source: include_str!("lisp/align.el"),
    },
    Library {
        name: "ansi-color",
        dir: "",
        source: include_str!("lisp/ansi-color.el"),
    },
    Library {
        name: "auth-source",
        dir: "",
        source: include_str!("lisp/auth-source.el"),
    },
    Library {
        name: "avl-tree",
        dir: "emacs-lisp",
        source: include_str!("lisp/avl-tree.el"),
    },
    Library {
        name: "benchmark",
        dir: "emacs-lisp",
        source: include_str!("lisp/benchmark.el"),
    },
    Library {
        name: "cal-iso",
        dir: "calendar",
        source: include_str!("lisp/cal-iso.el"),
    },
    Library {
        name: "cal-julian",
        dir: "calendar",
        source: include_str!("lisp/cal-julian.el"),
    },
    Library {
        name: "cal-loaddefs",
        dir: "calendar",
        source: include_str!("lisp/cal-loaddefs.el"),
    },
    Library {
        name: "cal-menu",
        dir: "calendar",
        source: include_str!("lisp/cal-menu.el"),
    },
    Library {
        name: "calendar",
        dir: "calendar",
        source: include_str!("lisp/calendar.el"),
    },
    Library {
        name: "char-fold",
        dir: "",
        source: include_str!("lisp/char-fold.el"),
    },
    Library {
        name: "char-fold-data",
        dir: "",
        source: include_str!("lisp/char-fold-data.el"),
    },
    Library {
        name: "cl-print",
        dir: "emacs-lisp",
        source: include_str!("lisp/cl-print.el"),
    },
    Library {
        name: "color",
        dir: "",
        source: include_str!("lisp/color.el"),
    },
    Library {
        name: "derived",
        dir: "emacs-lisp",
        source: include_str!("lisp/derived.el"),
    },
    Library {
        name: "dom",
        dir: "",
        source: include_str!("lisp/dom.el"),
    },
    Library {
        name: "eieio",
        dir: "emacs-lisp",
        source: include_str!("lisp/eieio.el"),
    },
    Library {
        name: "eieio-base",
        dir: "emacs-lisp",
        source: include_str!("lisp/eieio-base.el"),
    },
    Library {
        name: "eieio-core",
        dir: "emacs-lisp",
        source: include_str!("lisp/eieio-core.el"),
    },
    Library {
        name: "elp",
        dir: "emacs-lisp",
        source: include_str!("lisp/elp.el"),
    },
    Library {
        name: "epg",
        dir: "",
        source: include_str!("lisp/epg.el"),
    },
    Library {
        name: "epg-config",
        dir: "",
        source: include_str!("lisp/epg-config.el"),
    },
    Library {
        name: "ewoc",
        dir: "emacs-lisp",
        source: include_str!("lisp/ewoc.el"),
    },
    Library {
        name: "format-spec",
        dir: "",
        source: include_str!("lisp/format-spec.el"),
    },
    Library {
        name: "generator",
        dir: "emacs-lisp",
        source: include_str!("lisp/generator.el"),
    },
    Library {
        name: "hex-util",
        dir: "",
        source: include_str!("lisp/hex-util.el"),
    },
    Library {
        name: "hierarchy",
        dir: "emacs-lisp",
        source: include_str!("lisp/hierarchy.el"),
    },
    Library {
        name: "holiday-loaddefs",
        dir: "calendar",
        source: include_str!("lisp/holiday-loaddefs.el"),
    },
    Library {
        name: "holidays",
        dir: "calendar",
        source: include_str!("lisp/holidays.el"),
    },
    Library {
        name: "icons",
        dir: "emacs-lisp",
        source: include_str!("lisp/icons.el"),
    },
    Library {
        name: "imenu",
        dir: "",
        source: include_str!("lisp/imenu.el"),
    },
    Library {
        name: "inline",
        dir: "emacs-lisp",
        source: include_str!("lisp/inline.el"),
    },
    Library {
        name: "iso8601",
        dir: "calendar",
        source: include_str!("lisp/iso8601.el"),
    },
    Library {
        name: "lisp-mnt",
        dir: "emacs-lisp",
        source: include_str!("lisp/lisp-mnt.el"),
    },
    Library {
        name: "outline",
        dir: "",
        source: include_str!("lisp/outline.el"),
    },
    Library {
        name: "parse-time",
        dir: "calendar",
        source: include_str!("lisp/parse-time.el"),
    },
    Library {
        name: "password-cache",
        dir: "",
        source: include_str!("lisp/password-cache.el"),
    },
    Library {
        name: "pp",
        dir: "emacs-lisp",
        source: include_str!("lisp/pp.el"),
    },
    Library {
        name: "range",
        dir: "emacs-lisp",
        source: include_str!("lisp/range.el"),
    },
    Library {
        name: "regexp-opt",
        dir: "emacs-lisp",
        source: include_str!("lisp/regexp-opt.el"),
    },
    Library {
        name: "regi",
        dir: "emacs-lisp",
        source: include_str!("lisp/regi.el"),
    },
    Library {
        name: "rfc6068",
        dir: "mail",
        source: include_str!("lisp/rfc6068.el"),
    },
    Library {
        name: "ring",
        dir: "emacs-lisp",
        source: include_str!("lisp/ring.el"),
    },
    Library {
        name: "rx",
        dir: "emacs-lisp",
        source: include_str!("lisp/rx.el"),
    },
    Library {
        name: "skeleton",
        dir: "",
        source: include_str!("lisp/skeleton.el"),
    },
    Library {
        name: "so-long",
        dir: "",
        source: include_str!("lisp/so-long.el"),
    },
    Library {
        name: "sort",
        dir: "",
        source: include_str!("lisp/sort.el"),
    },
    Library {
        name: "soundex",
        dir: "",
        source: include_str!("lisp/soundex.el"),
    },
    Library {
        name: "svg",
        dir: "",
        source: include_str!("lisp/svg.el"),
    },
    Library {
        name: "tabify",
        dir: "",
        source: include_str!("lisp/tabify.el"),
    },
    Library {
        name: "tempo",
        dir: "",
        source: include_str!("lisp/tempo.el"),
    },
    Library {
        name: "text-property-search",
        dir: "emacs-lisp",
        source: include_str!("lisp/text-property-search.el"),
    },
    Library {
        name: "thingatpt",
        dir: "",
        source: include_str!("lisp/thingatpt.el"),
    },
    Library {
        name: "thunk",
        dir: "emacs-lisp",
        source: include_str!("lisp/thunk.el"),
    },
    Library {
        name: "time-stamp",
        dir: "",
        source: include_str!("lisp/time-stamp.el"),
    },
    Library {
        name: "trace",
        dir: "emacs-lisp",
        source: include_str!("lisp/trace.el"),
    },
    Library {
        name: "tty-colors",
        dir: "term",
        source: include_str!("lisp/tty-colors.el"),
    },
    Library {
        name: "wid-edit",
        dir: "",
        source: include_str!("lisp/wid-edit.el"),
    },
    Library {
        name: "xml",
        dir: "",
        source: include_str!("lisp/xml.el"),
    },
];

/// The bundled library `file` names: a bare name, with or without `.el`.
/// A name with a directory component is a path, never a library.
pub fn find(file: &str) -> Option<&'static Library> {
    if file.contains('/') {
        return None;
    }
    let stem = file.strip_suffix(".el").unwrap_or(file);
    LIBRARIES.iter().find(|l| l.name == stem)
}

/// The path `load-file-name` reports while a bundled library loads.
pub fn virtual_path(lib: &Library) -> String {
    let root = "/usr/local/share/emacs/31.1/lisp";
    if lib.dir.is_empty() {
        format!("{root}/{}.el", lib.name)
    } else {
        format!("{root}/{}/{}.el", lib.dir, lib.name)
    }
}
