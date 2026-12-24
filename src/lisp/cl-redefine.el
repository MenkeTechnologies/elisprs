;;; cl-redefine.el --- structs of the core prelude, over the real classes  -*- lexical-binding: t; -*-

;; The core prelude needs these structs before cl-macs.el and cl-preloaded.el
;; are loaded, so its bootstrap `cl-defstruct' defines them without a class.
;; They are defined again here, from the upstream forms; the slot layouts are
;; the same, so instances made earlier stay valid.

;; syntax.el
(cl-defstruct (ppss
               (:constructor make-ppss)
               (:copier nil)
               (:type list))
  (depth nil :documentation "Depth in parens.")
  (innermost-start
   nil :documentation
   "Character address of start of innermost containing list; nil if none.")
  (last-complete-sexp-start
   nil :documentation
   "Character address of start of last complete sexp terminated.")
  (string-terminator nil :documentation "\
Non-nil if inside a string.
\(it is the character that will terminate the string, or t if the
string should be terminated by a generic string delimiter.)")
  (comment-depth nil :documentation "\
nil if outside a comment, t if inside a non-nestable comment,
else an integer (the current comment nesting).")
  (quoted-p nil :documentation "t if following a quote character.")
  (min-depth
   nil :documentation "The minimum depth in parens encountered during this scan.")
  (comment-style nil :documentation "Style of comment, if any.")
  (comment-or-string-start
   nil :documentation
   "Character address of start of comment or string; nil if not in one.")
  (open-parens
   nil :documentation
   "List of positions of currently open parens, outermost first.")
  (two-character-syntax nil :documentation "\
When the last position scanned holds the first character of a
\(potential) two character construct, the syntax of that position,
otherwise nil.  That construct can be a two character comment
delimiter or an Escaped or Char-quoted character."))

;; oclosure.el
(cl-defstruct (oclosure--class
               (:constructor nil)
               (:constructor oclosure--class-make
                ( name docstring slots parents allparents
                  &aux (index-table (oclosure--index-table slots))))
               (:include cl--class)
               (:copier nil))
  "Metaclass for OClosure classes."
  ;; The `allparents' slot is used for the predicate that checks if a given
  ;; object is an OClosure of a particular type.
  (allparents nil :read-only t :type (list-of symbol)))

;; text-property-search.el
(cl-defstruct (prop-match)
  beginning end value)

;; cl-extra.el
(cl-defstruct (cl--random-state
               (:copier nil)
               (:predicate cl-random-state-p)
               (:constructor nil)
               (:constructor cl--make-random-state (vec)))
  (i -1) (j 30) vec)

;; oclosure.el roots `oclosure' at the built-in class `closure'.
(setf (cl--class-parents (cl--find-class 'oclosure))
      (list (cl--find-class 'closure)))

;; inline.el is not preloaded in Emacs: `define-inline' is an autoload there.
(setq features (delq 'inline features))

;; cl-macs.el defines these only once `cl--define-derived-type' exists, which
;; is after its own load here.
(cl-deftype character () (declare (parents fixnum natnum))
            '(and fixnum natnum))
(cl-deftype base-char () (declare (parents character))
            '(satisfies characterp))
(cl-deftype extended-char () (declare (parents character))
            '(and character (not base-char)))
(cl-deftype real (&optional min max)
  (list 'and 'number
        (if (memq min '(* nil)) t
          `(satisfies . ,(if (consp min)
                             (lambda (val) (> val (car min)))
                           (lambda (val) (>= val min)))))
        (if (memq max '(* nil)) t
          `(satisfies . ,(if (consp max)
                             (lambda (val) (< val (car max)))
                           (lambda (val) (<= val max)))))))
