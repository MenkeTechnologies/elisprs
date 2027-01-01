;;; coding-31.el --- coding systems and file text  -*- lexical-binding: t -*-

;; The variables and primitives of coding.c and fileio.c that Lisp programs
;; see, over the conversions of src/coding.rs, and mule.el's functions over
;; them, verbatim.

;;; coding.c, fileio.c

(defvar coding-system-for-read nil
  "Specify the coding system for read operations.")
(defvar coding-system-for-write nil
  "Specify the coding system for write operations.")
(defvar last-coding-system-used nil
  "Coding system used in the latest file or process I/O.")
(defvar locale-coding-system 'utf-8-unix
  "Coding system to use with system messages.")
(defvar file-name-coding-system nil
  "Coding system for encoding file names.")
(defvar default-file-name-coding-system 'utf-8-unix
  "Default coding system for encoding file names.")
(defvar default-process-coding-system '(utf-8-unix . utf-8-unix)
  "Cons of coding systems used for process I/O by default.")
(defvar process-coding-system-alist nil
  "Alist to decide a coding system to use for a process I/O operation.")
(defvar network-coding-system-alist nil
  "Alist to decide a coding system to use for a network I/O operation.")
(defvar inhibit-eol-conversion nil
  "Non-nil means always inhibit code conversion of end-of-line format.")
(defvar inhibit-null-byte-detection nil
  "If non-nil, Emacs ignores null bytes on code detection.")
(defvar inhibit-iso-escape-detection nil
  "If non-nil, Emacs ignores ISO-2022 escape sequences during code detection.")
(defvar coding-system-require-warning nil
  "Internal use only.")
(defvar enable-character-translation t
  "Non-nil enables character translation while encoding and decoding.")
(defvar set-auto-coding-function nil
  "If non-nil, a function to call to decide a coding system of file.")
(defvar after-insert-file-functions nil
  "A list of functions to be called at the end of `insert-file-contents'.")
(defvar write-region-annotate-functions nil
  "A list of functions to be called at the start of `write-region'.")
(defvar write-region-post-annotation-function nil
  "Function to call after `write-region' completes.")
(defvar auto-coding-file-name nil)
(defvar-local buffer-file-coding-system-explicit nil
  "The file coding system explicitly specified for the current buffer.")
(defvar set-auto-coding-for-load nil
  "Non-nil means respect a \"unibyte: t\" entry in file local variables.")
(defvar file-coding-system-alist
  (list
   (quote ("\.tzst\'" no-conversion . no-conversion))
   (quote ("\.zst\'" no-conversion . no-conversion))
   (quote ("\.dz\'" no-conversion . no-conversion))
   (quote ("\.txz\'" no-conversion . no-conversion))
   (quote ("\.xz\'" no-conversion . no-conversion))
   (quote ("\.lzma\'" no-conversion . no-conversion))
   (quote ("\.lz\'" no-conversion . no-conversion))
   (quote ("\.g?z\'" no-conversion . no-conversion))
   (quote ("\.\(?:tgz\|svgz\|sifz\)\'" no-conversion . no-conversion))
   (quote ("\.tbz2?\'" no-conversion . no-conversion))
   (quote ("\.bz2\'" no-conversion . no-conversion))
   (quote ("\.Z\'" no-conversion . no-conversion))
   (quote ("\.elc\'" . utf-8-emacs))
   (quote ("\.el\'" . prefer-utf-8))
   (quote ("\.utf\(-8\)?\'" . utf-8))
   (quote ("\.xml\'" . xml-find-file-coding-system))
   (quote ("\(\`\|/\)loaddefs.el\'" raw-text . raw-text-unix))
   (quote ("\.tar\'" no-conversion . no-conversion))
   (quote ("\.po[tx]?\'\|\.po\." . po-find-file-coding-system))
   (quote ("\.\(tex\|ltx\|dtx\|drv\)\'" . latexenc-find-file-coding-system))
   (quote ("" undecided)))
  "Alist to decide a coding system to use for a file I/O operation.")

(defun coding-system-plist (coding-system)
  "Return the property list of CODING-SYSTEM."
  (cdr (assq (coding-system-base coding-system) coding-system--plists)))

(defun coding-system-aliases (coding-system)
  "Return the list of aliases of CODING-SYSTEM."
  (let* ((base (coding-system-base coding-system))
         (eol (coding-system-eol-type coding-system))
         (names (cons base nil)))
    (dolist (cell coding-system--alias-alist)
      (when (eq (cdr cell) base)
        (push (car cell) names)))
    (setq names (cons base (delq base names)))
    (if (and (integerp eol) (vectorp (coding-system-eol-type base)))
        (mapcar (lambda (name) (aref (coding-system-eol-type name) eol)) names)
      names)))

(defun find-operation-coding-system (operation &rest arguments)
  "Choose a coding system for an operation based on the target name."
  (let* ((target (nth (pcase operation
                        ((or 'insert-file-contents 'call-process 'start-process) 0)
                        ((or 'write-region 'call-process-region) 2)
                        ('open-network-stream 3))
                      arguments))
         (name (if (consp target) (car target) target))
         (chain (pcase operation
                  ((or 'insert-file-contents 'write-region) file-coding-system-alist)
                  ('open-network-stream network-coding-system-alist)
                  (_ process-coding-system-alist)))
         (result nil))
    (when (stringp name)
      (while (and chain (not result))
        (let ((elt (car chain)))
          (when (and (consp elt) (stringp (car elt)) (string-match-p (car elt) name))
            (let ((val (cdr elt)))
              (setq result
                    (cond ((consp val) val)
                          ((not (symbolp val)) nil)
                          ((coding-system-p val) (cons val val))
                          ((not (fboundp val)) nil)
                          (t (let ((v (funcall val (cons operation arguments))))
                               (if (consp v) v (and v (cons v v))))))
                    chain (if result chain (list nil))))))
        (setq chain (cdr chain))))
    result))

(defun detect-coding-string (string &optional highest)
  "Detect coding system of the text in STRING."
  (let ((found (--detect-coding-- string)))
    (if highest found (list found))))

(defun detect-coding-region (start end &optional highest)
  "Detect coding system of the text in the region between START and END."
  (detect-coding-string (buffer-substring-no-properties start end) highest))

(defun coding--convert-region (start end coding-system destination converter)
  (if coding-system
      (let* ((from (min start end))
             (to (max start end))
             (text (funcall converter (buffer-substring-no-properties from to)
                            coding-system)))
        (cond ((eq destination t) text)
              (destination
               (with-current-buffer destination
                 (save-excursion (insert text)))
               (length text))
              (t
               ;; Point stays before the text, after it, or inside it at the
               ;; start.
               (let ((after (and (>= (point) to) (- (point) to)))
                     (before (<= (point) from)))
                 (save-excursion
                   (goto-char from)
                   (delete-region from to)
                   (insert text))
                 (unless before
                   (goto-char (if after (+ from (length text) after) from)))
                 nil))))
    (and (eq destination t) (buffer-substring start end))))

(defun encode-coding-region (start end coding-system &optional destination)
  "Encode the current region using CODING-SYSTEM."
  (interactive "r\nzCoding system: ")
  (coding--convert-region start end coding-system destination
                          #'encode-coding-string))

(defun decode-coding-region (start end coding-system &optional destination)
  "Decode the current region from the specified coding system."
  (interactive "r\nzCoding system: ")
  (coding--convert-region start end coding-system destination
                          #'decode-coding-string))

(defun coding--replace-region (beg end text)
  (save-excursion
    (goto-char beg)
    (insert text)
    (delete-region (point) (+ (point) (- end beg))))
  (length text))

(defun base64-encode-region (beg end &optional no-line-break)
  "Base64-encode the region between BEG and END."
  (interactive "r")
  (let ((from (min beg end)) (to (max beg end)))
    (coding--replace-region
     from to (base64-encode-string (buffer-substring-no-properties from to)
                                   no-line-break))))

(defun base64url-encode-region (beg end &optional no-pad)
  "Base64url-encode the region between BEG and END."
  (interactive "r")
  (let ((from (min beg end)) (to (max beg end)))
    (coding--replace-region
     from to (base64url-encode-string (buffer-substring-no-properties from to)
                                      no-pad))))

(defun base64-decode-region (beg end &optional base64url ignore-invalid)
  "Base64-decode the region between BEG and END."
  (interactive "r")
  (let ((from (min beg end)) (to (max beg end)))
    (coding--replace-region
     from to (base64-decode-string (buffer-substring-no-properties from to)
                                   base64url ignore-invalid))))

(defun encode-coding-char (char coding-system &optional _charset)
  "Encode CHAR by CODING-SYSTEM and return the resulting string.
If CODING-SYSTEM can't safely encode CHAR, return nil."
  (let ((str (string char)))
    (unless (unencodable-char-position 0 1 coding-system nil str)
      (encode-coding-string str coding-system t))))

(defun unencodable-char-position (start end coding-system &optional count string)
  "Return position of first un-encodable character in a region."
  (let* ((text (if string (substring string start end)
                 (buffer-substring-no-properties start end)))
         (found nil)
         (i 0))
    (while (and (< i (length text))
                (or (null found) (and count (< (length found) count))))
      (let ((s (substring text i (1+ i))))
        (unless (or (string-match-p "[[:ascii:]]" s)
                    (equal s (substring-no-properties
                              (decode-coding-string
                               (encode-coding-string s coding-system)
                               coding-system))))
          (push (+ start i) found)))
      (setq i (1+ i)))
    (if count (nreverse found) (car found))))

(defvar-local coding--visited-modtime 0)

(defun visited-file-modtime ()
  "Return the current buffer's recorded visited file modification time."
  coding--visited-modtime)

(defun set-visited-file-modtime (&optional time-flag)
  "Update buffer's recorded modification time from the visited file's time."
  (setq coding--visited-modtime
        (cond ((memq time-flag '(0 -1)) time-flag)
              (time-flag (time-convert time-flag 'list))
              (t (let ((attrs (and buffer-file-name (file-attributes buffer-file-name))))
                   (if attrs (file-attribute-modification-time attrs) -1)))))
  nil)

(defun clear-visited-file-modtime ()
  "Clear out records of last mod time of visited file."
  (setq coding--visited-modtime 0)
  nil)

(defun verify-visited-file-modtime (&optional buf)
  "Return t if last mod time of BUF's visited file matches what BUF records."
  (with-current-buffer (or buf (current-buffer))
    (or (eq coding--visited-modtime 0)
        (null buffer-file-name)
        (let ((attrs (file-attributes buffer-file-name)))
          (if attrs
              (and (consp coding--visited-modtime)
                   (time-equal-p (file-attribute-modification-time attrs)
                                 coding--visited-modtime))
            (eq coding--visited-modtime -1))))))

(defun coding--file-coding (filename bytes visit beg end replace)
  "The coding system to decode BYTES, the contents of FILENAME, with."
  (let ((coding
         (or coding-system-for-read
             (and set-auto-coding-function
                  (not (string-empty-p bytes))
                  (let ((size (length bytes)))
                    (with-temp-buffer
                      (set-buffer-multibyte nil)
                      (insert (if (> size 4096)
                                  (concat (substring bytes 0 1024) (substring bytes -3072))
                                bytes))
                      (goto-char (point-min))
                      (funcall set-auto-coding-function filename (min size 4096)))))
             (car-safe (find-operation-coding-system
                        'insert-file-contents filename visit beg end replace))
             'undecided)))
    (if enable-multibyte-characters
        coding
      (if (memq (coding-system-type coding) '(raw-text))
          coding
        'raw-text-unix))))

(defun insert-file-contents (filename &optional visit beg end replace)
  "Insert contents of file FILENAME after point.
Returns list of absolute file name and number of characters inserted."
  (interactive "*fInsert file: ")
  (barf-if-buffer-read-only)
  (setq filename (expand-file-name filename))
  (let ((handler (find-file-name-handler filename 'insert-file-contents)))
    (if handler
        (funcall handler 'insert-file-contents filename visit beg end replace)
      (when (and visit (or beg end))
        (error "Attempt to visit less than an entire file"))
      (when (and visit (not replace) (> (buffer-size) 0))
        (error "Cannot do file visiting in a non-empty buffer"))
      (let* ((failure nil)
             (bytes (condition-case err
                        (--file-bytes-- filename beg end)
                      ;; A file that does not exist is still visited; the error
                      ;; is signaled once the buffer knows its name.
                      (file-missing (if visit (progn (setq failure err) "")
                                      (signal (car err) (cdr err))))))
             (inserted 0))
        (let ((buffer-undo-list (if visit t buffer-undo-list)))
          (let ((text (--decode-file-text--
                       bytes (coding--file-coding filename bytes visit beg end replace))))
            (setq inserted
                  (if replace
                      (coding--replace-buffer-text text)
                    (save-excursion (insert text))
                    (length text)))))
        (setq inserted (after-insert-file-set-coding inserted visit))
        (when visit
          (unless (eq buffer-undo-list t) (setq buffer-undo-list nil))
          (setq buffer-file-name filename)
          (set-visited-file-modtime)
          (set-buffer-modified-p nil)
          (when failure (signal (car failure) (cdr failure))))
        (dolist (f after-insert-file-functions)
          (when (functionp f)
            (let ((n (save-excursion (funcall f inserted))))
              (when n (setq inserted n)))))
        (list filename inserted)))))

(defun coding--replace-buffer-text (text)
  "Make the accessible text TEXT, keeping what it begins and ends with already.
Return how many characters were inserted."
  (let* ((old (buffer-substring-no-properties (point-min) (point-max)))
         (shorter (min (length old) (length text)))
         (head (let ((n (compare-strings old nil nil text nil nil)))
                 (if (eq n t) shorter (1- (abs n)))))
         (tail 0)
         (pt (point)))
    (while (and (< (+ head tail) shorter)
                (eq (aref old (- (length old) tail 1))
                    (aref text (- (length text) tail 1))))
      (setq tail (1+ tail)))
    (goto-char (+ (point-min) head))
    (delete-region (point) (- (point-max) tail))
    (insert (substring text head (- (length text) tail)))
    (goto-char (min pt (point-max)))
    (- (length text) head tail)))

(defun coding--write-coding (start end filename append visit)
  "The coding system `write-region' encodes with (`choose_write_coding_system')."
  (let* ((coding
          (or coding-system-for-write
              (and (or (stringp start) (not (local-variable-p 'buffer-file-coding-system)))
                   (cdr-safe (find-operation-coding-system
                              'write-region start end filename append visit)))
              buffer-file-coding-system
              (default-value 'buffer-file-coding-system)))
         (eol (coding-system-eol-type coding)))
    (when (eq (coding-system-base coding) 'undecided)
      (setq coding (coding-system-change-text-conversion coding 'utf-8)))
    (if (vectorp eol)
        (let ((default (coding-system-eol-type
                        (or (default-value 'buffer-file-coding-system) 'undecided))))
          (if (integerp default)
              (coding-system-change-eol-conversion coding default)
            coding))
      coding)))

(defun write-region (start end filename &optional append visit lockname mustbenew)
  "Write current region into specified file."
  (interactive "r\nFWrite region to file: \ni\ni\ni\np")
  (setq filename (expand-file-name filename))
  (let ((visit-file (if (stringp visit) (expand-file-name visit) filename))
        (handler (or (find-file-name-handler filename 'write-region)
                     (and (stringp visit) (find-file-name-handler visit 'write-region)))))
    (if handler
        (funcall handler 'write-region start end filename append visit lockname mustbenew)
      (when (and mustbenew (not (eq mustbenew 'excl)) (file-exists-p filename))
        (unless (yes-or-no-p (format "File %s already exists; overwrite anyway? " filename))
          (signal 'file-already-exists (list "File already exists" filename))))
      (let* ((text (cond ((stringp start) start)
                         ((null start)
                          (save-restriction (widen)
                                            (buffer-substring-no-properties
                                             (point-min) (point-max))))
                         (t (buffer-substring-no-properties start end))))
             (coding (coding--write-coding start end filename append visit)))
        (--write-file-bytes-- (encode-coding-string text coding) filename append
                              (eq mustbenew 'excl))
        (setq last-coding-system-used coding)
        (when (or (eq visit t) (stringp visit))
          (setq buffer-file-name visit-file)
          (set-visited-file-modtime)
          (set-buffer-modified-p nil))
        nil))))

(defun insert-byte (byte count &optional inherit)
  "Insert COUNT (second arg) copies of BYTE (first arg)."
  (when (or (< byte 0) (> byte 255))
    (signal 'args-out-of-range (list byte 0 255)))
  (insert-char (if (and (>= byte 128) enable-multibyte-characters)
                   (+ byte #x3FFF00)
                 byte)
               count inherit))

(defun locale-info (item)
  "Access locale data ITEM for the current C locale, if available."
  (pcase item
    ('codeset "UTF-8")
    ('days ["Sunday" "Monday" "Tuesday" "Wednesday" "Thursday" "Friday" "Saturday"])
    ('months ["January" "February" "March" "April" "May" "June" "July"
              "August" "September" "October" "November" "December"])))

;;; mule.el, verbatim

(defun coding-system-get (coding-system prop)
  "Extract a value from CODING-SYSTEM's property list for property PROP.
For compatibility with Emacs 20/21, this accepts old-style symbols
like `mime-charset' as well as the current style like `:mime-charset'."
  (or (plist-get (coding-system-plist coding-system) prop)
      (if (not (keywordp prop))
	  ;; For backward compatibility.
	  (if (eq prop 'ascii-incompatible)
	      (not (plist-get (coding-system-plist coding-system)
			      :ascii-compatible-p))
	    (plist-get (coding-system-plist coding-system)
		       (intern (concat ":" (symbol-name prop))))))))

(defun coding-system-category (coding-system)
  "Return a category symbol of CODING-SYSTEM."
  (plist-get (coding-system-plist coding-system) :category))

(defun coding-system-type (coding-system)
  "Return the coding type of CODING-SYSTEM.
A coding type is a symbol indicating the encoding method of CODING-SYSTEM.
See the function `define-coding-system' for more detail."
  (plist-get (coding-system-plist coding-system) :coding-type))

(defun coding-system-mnemonic (coding-system)
  "Return the mnemonic character of CODING-SYSTEM.
The mnemonic character of a coding system is used in mode line to
indicate the coding system.  If CODING-SYSTEM is nil, return ?=."
  (plist-get (coding-system-plist coding-system) :mnemonic))

(defun coding-system-doc-string (coding-system)
  "Return the documentation string for CODING-SYSTEM."
  (plist-get (coding-system-plist coding-system) :docstring))

(defun coding-system-charset-list (coding-system)
  "Return list of charsets supported by CODING-SYSTEM.
If CODING-SYSTEM supports all ISO-2022 charsets, return `iso-2022'.
If CODING-SYSTEM supports all emacs-mule charsets, return `emacs-mule'."
  (plist-get (coding-system-plist coding-system) :charset-list))

(defun merge-coding-systems (first second)
  "Fill in any unspecified aspects of coding system FIRST from SECOND.
Return the resulting coding system."
  (let ((base (coding-system-base second))
	(eol (coding-system-eol-type second)))
    ;; If FIRST doesn't specify text conversion, merge with that of SECOND.
    (if (eq (coding-system-base first) 'undecided)
	(setq first (coding-system-change-text-conversion first base)))
    ;; If FIRST doesn't specify eol conversion, merge with that of SECOND.
    (if (and (vectorp (coding-system-eol-type first))
	     (numberp eol) (>= eol 0) (<= eol 2))
	(setq first (coding-system-change-eol-conversion
		     first eol)))
    first))

(defun modify-coding-system-alist (target-type regexp coding-system)
  "Modify one of look up tables for finding a coding system on I/O operation.
There are three of such tables, `file-coding-system-alist',
`process-coding-system-alist', and `network-coding-system-alist'.

TARGET-TYPE specifies which of them to modify.
If it is `file', it affects `file-coding-system-alist' (which see).
If it is `process', it affects `process-coding-system-alist' (which see).
If it is `network', it affects `network-coding-system-alist' (which see).

REGEXP is a regular expression matching a target of I/O operation.
The target is a file name if TARGET-TYPE is `file', a program name if
TARGET-TYPE is `process', or a network service name or a port number
to connect to if TARGET-TYPE is `network'.

CODING-SYSTEM is a coding system to perform code conversion on the I/O
operation, or a cons cell (DECODING . ENCODING) specifying the coding
systems for decoding and encoding respectively, or a function symbol
which, when called, returns such a cons cell."
  (or (memq target-type '(file process network))
      (error "Invalid target type: %s" target-type))
  (or (stringp regexp)
      (and (eq target-type 'network) (integerp regexp))
      (error "Invalid regular expression: %s" regexp))
  (if (symbolp coding-system)
      (if (not (fboundp coding-system))
	  (progn
	    (check-coding-system coding-system)
	    (setq coding-system (cons coding-system coding-system))))
    (check-coding-system (car coding-system))
    (check-coding-system (cdr coding-system)))
  (cond ((eq target-type 'file)
	 (let ((slot (assoc regexp file-coding-system-alist)))
	   (if slot
	       (setcdr slot coding-system)
	     (setq file-coding-system-alist
		   (cons (cons regexp coding-system)
			 file-coding-system-alist)))))
	((eq target-type 'process)
	 (let ((slot (assoc regexp process-coding-system-alist)))
	   (if slot
	       (setcdr slot coding-system)
	     (setq process-coding-system-alist
		   (cons (cons regexp coding-system)
			 process-coding-system-alist)))))
	(t
	 (let ((slot (assoc regexp network-coding-system-alist)))
	   (if slot
	       (setcdr slot coding-system)
	     (setq network-coding-system-alist
		   (cons (cons regexp coding-system)
			 network-coding-system-alist)))))))

(defun find-new-buffer-file-coding-system (coding)
  "Return a coding system for a buffer when a file of CODING is inserted.
The local variable `buffer-file-coding-system' of the current buffer
is set to the returned value.
Return nil if there's no need to set `buffer-file-coding-system'."
  (let (local-coding local-eol
	found-coding found-eol
	new-coding new-eol)
    (if (null coding)
	;; Nothing found about coding.
	nil

      ;; Get information of `buffer-file-coding-system' in LOCAL-EOL
      ;; and LOCAL-CODING.
      (setq local-eol (coding-system-eol-type buffer-file-coding-system))
      (if (null (numberp local-eol))
	  ;; But eol-type is not yet set.
	  (setq local-eol nil))
      (if (and buffer-file-coding-system
	       (not (eq (coding-system-type buffer-file-coding-system)
			'undecided)))
	  (setq local-coding (coding-system-base buffer-file-coding-system)))

      (if (and (local-variable-p 'buffer-file-coding-system)
	       local-eol local-coding)
	  ;; The current buffer has already set full coding-system, we
	  ;; had better not change it.
	  nil

	(setq found-eol (coding-system-eol-type coding))
	(if (null (numberp found-eol))
  	    ;; But eol-type is not found.
	    ;; If EOL conversions are inhibited, force unix eol-type.
	    (setq found-eol (if inhibit-eol-conversion 0)))
	(setq found-coding (coding-system-base coding))

	(if (and (not found-eol) (eq found-coding 'undecided))
	    ;; No valid coding information found.
	    nil

	  ;; Some coding information (eol or text) found.

	  ;; The local setting takes precedence over the found one.
	  (setq new-coding (if (local-variable-p 'buffer-file-coding-system)
			       (or local-coding found-coding)
			     (or found-coding local-coding)))
	  (setq new-eol (if (local-variable-p 'buffer-file-coding-system)
			    (or local-eol found-eol)
			  (or found-eol local-eol)))

	  (let ((eol-type (coding-system-eol-type new-coding)))
	    (if (and (numberp new-eol) (vectorp eol-type))
		(aref eol-type new-eol)
	      new-coding)))))))

(defun after-insert-file-set-coding (inserted &optional visit)
  "Set `buffer-file-coding-system' of current buffer after text is inserted.
INSERTED is the number of characters that were inserted, as figured
in the situation before this function.  Return the number of characters
inserted, as figured in the situation after.  The two numbers can be
different if the buffer has become unibyte.
The optional second arg VISIT non-nil means that we are visiting a file."
  (if (and visit
	   coding-system-for-read
	   (not (eq coding-system-for-read 'auto-save-coding)))
      (setq buffer-file-coding-system-explicit
	    (cons coding-system-for-read nil)))
  (if last-coding-system-used
      (let ((coding-system
	     (find-new-buffer-file-coding-system last-coding-system-used)))
	(if coding-system
	    (setq buffer-file-coding-system coding-system))))
  inserted)

(defcustom auto-coding-alist
  ;; .exe and .EXE are added to support archive-mode looking at DOS
  ;; self-extracting exe archives.
  '(("\\.\\(\
arc\\|zip\\|lzh\\|lha\\|zoo\\|[jew]ar\\|xpi\\|rar\\|7z\\|squashfs\\|\
ARC\\|ZIP\\|LZH\\|LHA\\|ZOO\\|[JEW]AR\\|XPI\\|RAR\\|7Z\\|SQUASHFS\\)\\'"
     . no-conversion-multibyte)
    ("\\.\\(exe\\|EXE\\)\\'" . no-conversion)
    ("\\.\\(sx[dmicw]\\|odt\\|tar\\|t[bg]z\\)\\'" . no-conversion)
    ("\\.\\(gz\\|Z\\|bz\\|bz2\\|xz\\|gpg\\)\\'" . no-conversion)
    ("\\.\\(jpe?g\\|png\\|gif\\|tiff?\\|p[bpgn]m\\)\\'" . no-conversion)
    ("\\.pdf\\'" . no-conversion)
    ;; https://spec.editorconfig.org/ says:
    ;;     EditorConfig files must be UTF-8 encoded,
    ;;     with LF or CRLF line separators.
    ("/\\.editorconfig\\'" . utf-8)
    ("/#[^/]+#\\'" . utf-8-emacs-unix))
  "Alist of filename patterns vs corresponding coding systems.
Each element looks like (REGEXP . CODING-SYSTEM).
A file whose name matches REGEXP is decoded by CODING-SYSTEM on reading.

The settings in this alist take priority over `coding:' tags
in the file (see the function `set-auto-coding')
and the contents of `file-coding-system-alist'."
  :version "24.1"                       ; added xz
  :group 'files
  :group 'mule
  :type '(repeat (cons (regexp :tag "File name regexp")
		       (symbol :tag "Coding system"))))

(defcustom auto-coding-regexp-alist
  '(("\\`BABYL OPTIONS:[ \t]*-\\*-[ \t]*rmail[ \t]*-\\*-" . no-conversion)
    ("\\`\xFE\xFF" . utf-16be-with-signature)
    ("\\`\xFF\xFE" . utf-16le-with-signature)
    ("\\`\xEF\xBB\xBF" . utf-8-with-signature)
    ("\\`;ELC\024\0\0\0" . emacs-mule))	; Emacs 20-compiled
  "Alist of patterns vs corresponding coding systems.
Each element looks like (REGEXP . CODING-SYSTEM).
A file whose first bytes match REGEXP is decoded by CODING-SYSTEM on reading.

The settings in this alist take priority over `coding:' tags
in the file (see the function `set-auto-coding')
and the contents of `file-coding-system-alist'."
  :group 'files
  :group 'mule
  :type '(repeat (cons (regexp :tag "Regexp")
		       (symbol :tag "Coding system"))))

(defcustom auto-coding-functions '(sgml-xml-auto-coding-function
				   sgml-html-meta-auto-coding-function)
  "A list of functions which attempt to determine a coding system.

Each function in this list should be written to operate on the
current buffer, but should not modify it in any way.  The buffer
will contain the text of parts of the file.  Each function
should take one argument, SIZE, which says how many characters
\(starting from point) it should look at.  The function might be
called both when the file is visited and Emacs wants to decode
its contents, and when the file's buffer is about to be saved
and Emacs wants to determine how to encode its contents.

The name of the file is provided to the function via the variable
`auto-coding-file-name'.

If one of these functions succeeds in determining a coding
system, it should return that coding system.  Otherwise, it
should return nil.

If a file has a `coding:' tag, that takes precedence over these
functions, so they won't be called at all."
  :group 'files
  :group 'mule
  :type '(repeat function))

(defun auto-coding-alist-lookup (filename)
  "Return the coding system specified by `auto-coding-alist' for FILENAME."
  (let ((alist auto-coding-alist)
	(case-fold-search (file-name-case-insensitive-p filename))
	coding-system)
    (while (and alist (not coding-system))
      (if (string-match (car (car alist)) filename)
	  (setq coding-system (cdr (car alist)))
	(setq alist (cdr alist))))
    coding-system))

(defun auto-coding-regexp-alist-lookup (from to)
  "Lookup `auto-coding-regexp-alist' for the contents of the current buffer.
The value is a coding system is specified for the region FROM and TO,
or nil."
  (save-excursion
    (goto-char from)
    (let ((alist auto-coding-regexp-alist)
	  coding-system)
      (while (and alist (not coding-system))
	(let ((regexp (car (car alist))))
	  (if enable-multibyte-characters
	      (setq regexp (string-to-multibyte regexp)))
	  (if (re-search-forward regexp to t)
	      (setq coding-system (cdr (car alist)))
	    (setq alist (cdr alist)))))
      coding-system)))

(defun find-auto-coding (filename size)
  ;; FIXME: Shouldn't we use nil rather than "" to mean that there's no file?
  ;; FIXME: Clarify what the SOURCE is for in the return value?
  "Find a coding system for a file FILENAME of which SIZE bytes follow point.
These bytes should include at least the first 1k of the file
and the last 3k of the file, but the middle may be omitted.

FILENAME should be an absolute file name
or \"\" (which means that there is no associated file).
The function checks FILENAME against the variable `auto-coding-alist'.
If FILENAME doesn't match any entries in the variable, it checks the
contents of the current buffer following point against
`auto-coding-regexp-alist'.  If no match is found, it checks for a
`coding:' tag in the first one or two lines following point.  If no
`coding:' tag is found, it checks any local variables list in the last
3K bytes out of the SIZE bytes.  Finally, if none of these methods
succeed, it checks to see if any function in `auto-coding-functions'
gives a match.

If a coding system is specified, the return value is a cons
\(CODING . SOURCE), where CODING is the specified coding system and
SOURCE is a symbol `auto-coding-alist', `auto-coding-regexp-alist',
`:coding', or `auto-coding-functions' indicating by what CODING is
specified.  Note that the validity of CODING is not checked;
it's the caller's responsibility to check it.

If nothing is specified, the return value is nil."
  (or (let ((coding-system (auto-coding-alist-lookup filename)))
	(if coding-system
	    (cons coding-system 'auto-coding-alist)))
      ;; Try using `auto-coding-regexp-alist'.
      (let ((coding-system (auto-coding-regexp-alist-lookup (point)
							    (+ (point) size))))
	(if coding-system
	    (cons coding-system 'auto-coding-regexp-alist)))
      (let* ((case-fold-search t)
	     (head-start (point))
	     (head-end (+ head-start (min size 1024)))
	     (tail-start (+ head-start (max (- size 3072) 0)))
	     (tail-end (+ head-start size))
	     coding-system head-found tail-found char-trans)
	;; Try a short cut by searching for the string "coding:"
	;; and for "unibyte:" at the head and tail of SIZE bytes.
	(setq head-found (or (search-forward "coding:" head-end t)
			     (search-forward "unibyte:" head-end t)
			     (search-forward "enable-character-translation:"
					     head-end t)))
	(if (and head-found (> head-found tail-start))
	    ;; Head and tail are overlapped.
	    (setq tail-found head-found)
	  (goto-char tail-start)
	  (setq tail-found (or (search-forward "coding:" tail-end t)
			       (search-forward "unibyte:" tail-end t)
			       (search-forward "enable-character-translation:"
					       tail-end t))))

	;; At first check the head.
	(when head-found
	  (goto-char head-start)
	  (setq head-end (set-auto-mode-1))
	  (setq head-start (point))
	  (when (and head-end (< head-found head-end))
	    (goto-char head-start)
	    (when (and set-auto-coding-for-load
		       (re-search-forward
			"\\(.*;\\)?[ \t]*unibyte:[ \t]*\\([^ ;]+\\)"
			head-end t))
              (display-warning 'mule
                               (format "\"unibyte: t\" (in %s) is obsolete; \
use \"coding: 'raw-text\" instead."
                                       (file-relative-name filename))
                               :warning)
	      (setq coding-system 'raw-text))
	    (when (and (not coding-system)
		       (re-search-forward
			"\\(.*;\\)?[ \t]*coding:[ \t]*\\([^ ;]+\\)"
			head-end t))
	      (setq coding-system (intern (match-string 2))))
	    (when (re-search-forward
		   "\\(.*;\\)?[ \t]*enable-character-translation:[ \t]*\\([^ ;]+\\)"
		   head-end t)
	      (setq char-trans (match-string 2)))))

	;; If no coding: tag in the head, check the tail.
	;; Here we must pay attention to the case that the end-of-line
	;; is just "\r" and we can't use "^" nor "$" in regexp.
	(when (and tail-found (or (not coding-system) (not char-trans)))
	  (goto-char tail-start)
	  (re-search-forward "[\r\n]\^L" tail-end t)
	  (if (re-search-forward
	       "[\r\n]\\([^\r\n]*\\)[ \t]*Local Variables:[ \t]*\\([^\r\n]*\\)[\r\n]"
	       tail-end t)
	      ;; The prefix is what comes before "local variables:" in its
	      ;; line.  The suffix is what comes after "local variables:"
	      ;; in its line.
	      (let* ((prefix (regexp-quote (match-string 1)))
		     (suffix (regexp-quote (match-string 2)))
		     (re-coding
		      (concat
		       "[\r\n]" prefix
		       ;; N.B. without the \n below, the regexp can
		       ;; eat newlines.
		       "[ \t]*coding[ \t]*:[ \t]*\\([^ \t\r\n]+\\)[ \t]*"
		       suffix "[\r\n]"))
		     (re-unibyte
		      (concat
		       "[\r\n]" prefix
		       "[ \t]*unibyte[ \t]*:[ \t]*\\([^ \t\r\n]+\\)[ \t]*"
		       suffix "[\r\n]"))
		     (re-char-trans
		      (concat
		       "[\r\n]" prefix
		       "[ \t]*enable-character-translation[ \t]*:[ \t]*\\([^ \t\r\n]+\\)[ \t]*"
		       suffix "[\r\n]"))
		     (re-end
		      (concat "[\r\n]" prefix "[ \t]*End *:[ \t]*" suffix
			      "[\r\n]?"))
		     (pos (1- (point))))
		(forward-char -1)	; skip back \r or \n.
		(re-search-forward re-end tail-end 'move)
		(setq tail-end (point))
		(goto-char pos)
		(when (and set-auto-coding-for-load
			   (re-search-forward re-unibyte tail-end t))
                  (display-warning 'mule "\"unibyte: t\" is obsolete; \
use \"coding: 'raw-text\" instead." :warning)
		  (setq coding-system 'raw-text))
		(when (and (not coding-system)
			   (re-search-forward re-coding tail-end t))
		  (setq coding-system (intern (match-string 1))))
		(when (and (not char-trans)
			   (re-search-forward re-char-trans tail-end t))
		  (setq char-trans (match-string 1))))))
	(if coding-system
	    ;; If the coding-system name ends with "!", remove it and
	    ;; set char-trans to "nil".
	    (let ((name (symbol-name coding-system)))
	      (if (= (aref name (1- (length name))) ?!)
		  (setq coding-system (intern (substring name 0 -1))
			char-trans "nil"))))
	(when (and char-trans
		   (not (setq char-trans (intern char-trans))))
	  (make-local-variable 'enable-character-translation)
	  (setq enable-character-translation nil))
	(if coding-system
	    (cons coding-system :coding)))
      ;; Finally, try all the `auto-coding-functions'.
      (let ((funcs auto-coding-functions)
	    (coding-system nil))
	(while (and funcs (not coding-system))
	  (setq coding-system (ignore-errors
				(save-excursion
				  (goto-char (point-min))
				  (let ((auto-coding-file-name filename))
				    (funcall (pop funcs) size))))))
	(if coding-system
	    (cons coding-system 'auto-coding-functions)))))

(defun set-auto-coding (filename size)
  "Return coding system for a file FILENAME of which SIZE bytes follow point.
See `find-auto-coding' for how the coding system is found.
Return nil if an invalid coding system is found.

The variable `set-auto-coding-function' (which see) is set to this
function by default."
  (let ((found (find-auto-coding filename size)))
    (if (and found (coding-system-p (car found)))
	(car found))))

(defun set-buffer-file-coding-system (coding-system &optional force nomodify)
  "Set the file coding-system of the current buffer to CODING-SYSTEM.
This means that when you save the buffer, it will be converted
according to CODING-SYSTEM.  For a list of possible values of
CODING-SYSTEM, use \\[list-coding-systems].

If CODING-SYSTEM leaves the text conversion unspecified, or if it leaves
the end-of-line conversion unspecified, FORCE controls what to do.
If FORCE is nil, get the unspecified aspect (or aspects) from the buffer's
previous `buffer-file-coding-system' value (if it is specified there).
Otherwise, leave it unspecified.

This marks the buffer modified so that the succeeding \\[save-buffer]
surely saves the buffer with CODING-SYSTEM.  From a program, if you
don't want to mark the buffer modified, specify t for NOMODIFY.
If you know exactly what coding system you want to use,
just set the variable `buffer-file-coding-system' directly."
  (interactive
   (list (read-buffer-file-coding-system)
         current-prefix-arg))
  (check-coding-system coding-system)
  (if (and coding-system buffer-file-coding-system (null force))
      (setq coding-system
	    (merge-coding-systems coding-system buffer-file-coding-system)))
  (when (and (called-interactively-p 'interactive)
             ;; FIXME: For some reason
             ;;     (coding-system-get 'iso-2022-7bit :charset-list)
             ;; returns `iso-2022' rather than returning a list!
             (let ((css (coding-system-get coding-system :charset-list)))
               (not (and (listp css) (memq 'emacs css)))))
    ;; Check whether save would succeed, and jump to the offending char(s)
    ;; if not.
    (let ((css (find-coding-systems-region (point-min) (point-max))))
      (unless (or (eq (car css) 'undecided)
                  (memq (coding-system-base coding-system) css))
        (setq coding-system (select-safe-coding-system-interactively
                             (point-min) (point-max) css
                             (list coding-system))))))
  (setq buffer-file-coding-system coding-system)
  (if buffer-file-coding-system-explicit
      (setcdr buffer-file-coding-system-explicit coding-system)
    (setq buffer-file-coding-system-explicit (cons nil coding-system)))
  (unless nomodify
    (set-buffer-modified-p t))
  (force-mode-line-update))

(defun sgml-xml-auto-coding-function (size)
  "Determine whether the buffer is XML, and if so, its encoding.
This function is intended to be added to `auto-coding-functions'."
  (setq size (+ (point) size))
  (when (re-search-forward "\\`[[:space:]\n]*<\\?xml" size t)
    (let ((end (save-excursion
		 ;; This is a hack.
		 (re-search-forward "[\"']\\s-*\\?>" size t))))
      (when end
	(if (re-search-forward "encoding=[\"']\\(.+?\\)[\"']" end t)
	    (let* ((match (match-string 1))
                   (sym-name (downcase match))
                   (sym-name
                    ;; https://www.w3.org/TR/xml/#charencoding says:
                    ;; "Entities encoded in UTF-16 MUST [...] begin
                    ;; with the Byte Order Mark."  The trick below is
                    ;; based on the fact that utf-16be/le don't
                    ;; specify BOM, while utf-16-be/le do.
                    (cond
                     ((equal sym-name "utf-16le") "utf-16-le")
                     ((equal sym-name "utf-16be") "utf-16-be")
                     (t sym-name)))
		   (sym (intern sym-name)))
	      (if (coding-system-p sym)
                  ;; If the encoding tag is UTF-8 and the buffer's
                  ;; encoding is one of the variants of UTF-8, use the
                  ;; buffer's encoding.  This allows, e.g., saving an
                  ;; XML file as UTF-8 with BOM when the tag says UTF-8.
                  (let ((sym-type (coding-system-type sym))
                        (bfcs-type
                         (coding-system-type buffer-file-coding-system)))
                    ;; If the buffer is unibyte, its encoding is
                    ;; immaterial (it is just the default value of
                    ;; buffer-file-coding-system), so we ignore it.
                    ;; This situation happens when this function is
                    ;; called as part of visiting a file, as opposed
                    ;; to when saving a buffer to a file.
                    (if (and enable-multibyte-characters
                             ;; 'charset' and 'iso-2022' will signal
                             ;; an error in coding-system-equal, since
                             ;; they aren't coding-systems.  So test
                             ;; that up front.
                             (not (equal sym-type 'charset))
                             (not (equal sym-type 'iso-2022))
                             (coding-system-equal 'utf-8 sym-type)
                             (coding-system-equal 'utf-8 bfcs-type))
                        buffer-file-coding-system
		      sym))
		(message "Warning: unknown coding system \"%s\"" match)
		nil))
          ;; Files without an encoding tag should be UTF-8. But users
          ;; may be naive about encodings, and have saved the file from
          ;; another editor that does not help them get the encoding right.
          ;; Detect the encoding and warn the user if it is detected as
          ;; something other than UTF-8.
	  (let ((detected
                 (with-coding-priority '(utf-8)
                   (coding-system-base
                    (detect-coding-region (point-min) size t)))))
            ;; Pure ASCII always comes back as undecided.
            (if (memq detected
                      '(utf-8 utf-8-with-signature utf-8-hfs undecided))
                'utf-8
              (warn "File contents detected as %s.
  Consider adding an encoding attribute to the xml declaration,
  or saving as utf-8, as mandated by the xml specification." detected)
              detected)))))))

(defun sgml-html-meta-auto-coding-function (size)
  "If the buffer has an HTML meta tag, use it to determine encoding.
This function is intended to be added to `auto-coding-functions'."
  (let ((case-fold-search t))
    (setq size (min (+ (point) size)
		    (save-excursion
		      ;; Limit the search by the end of the HTML header.
		      (or (search-forward "</head>" (+ (point) size) t)
			  ;; In case of no header, search only 10 lines.
			  (forward-line 10))
		      (point))))
    ;; Make sure that the buffer really contains an HTML document, by
    ;; checking that it starts with a doctype or a <HTML> start tag
    ;; (allowing for whitespace at bob).  Note: 'DOCTYPE NETSCAPE' is
    ;; useful for Mozilla bookmark files.
    (when (and (re-search-forward "\\`[[:space:]\n]*\\(<!doctype[[:space:]\n]+\\(html\\|netscape\\)\\|<html\\)" size t)
	       (re-search-forward "<meta\\s-+\\(http-equiv=[\"']?content-type[\"']?\\s-+content=[\"']text/\\sw+;\\s-*\\)?charset=[\"']?\\(.+?\\)[\"'[:space:]/>]" size t))
      (let* ((match (match-string 2))
	     (sym (intern (downcase match))))
	(if (coding-system-p sym)
            ;; If the encoding tag is UTF-8 and the buffer's
            ;; encoding is one of the variants of UTF-8, use the
            ;; buffer's encoding.  This allows, e.g., saving an
            ;; HTML file as UTF-8 with BOM when the tag says UTF-8.
            (let ((sym-type (coding-system-type sym))
                  (bfcs-type
                   (coding-system-type buffer-file-coding-system)))
              (if (and enable-multibyte-characters
                       ;; 'charset' and 'iso-2022' will signal an error
                       ;; in coding-system-equal, since they aren't
                       ;; coding-systems.  So test that up front.
                       (not (equal sym-type 'charset))
                       (not (equal bfcs-type 'charset))
                       (not (equal sym-type 'iso-2022))
                       (not (equal bfcs-type 'iso-2022))
                       (coding-system-equal 'utf-8 sym-type)
                       (coding-system-equal 'utf-8 bfcs-type))
                  buffer-file-coding-system
		sym))
	  (message "Warning: unknown coding system \"%s\"" match)
	  nil)))))

(defun xml-find-file-coding-system (args)
  "Determine the coding system of an XML file without a declaration.
Strictly speaking, the file should be utf-8, but mistakes are
made, and there are genuine cases where XML fragments are saved,
with the encoding properly specified in a master document, or
added by processing software."
  (if (eq (car args) 'insert-file-contents)
      (let ((detected
             (with-coding-priority '(utf-8)
               (coding-system-base
                (detect-coding-region (point-min) (point-max) t))))
            (bom (list (char-after 1) (char-after 2))))
        (cond
         ((equal bom '(#xFE #xFF))
          'utf-16be-with-signature)
         ((equal bom '(#xFF #xFE))
          'utf-16le-with-signature)
         ;; Pure ASCII always comes back as undecided.
         ((memq detected '(utf-8 undecided))
          'utf-8)
         ((eq detected 'utf-16le-with-signature) 'utf-16le-with-signature)
         ((eq detected 'utf-16be-with-signature) 'utf-16be-with-signature)
         (t
          (warn "File contents detected as %s.
  Consider adding an xml declaration with the encoding specified,
  or saving as utf-8, as mandated by the xml specification." detected)
          detected)))
    ;; Don't interfere with the user's wishes for saving the buffer.
    ;; We did what we could when the buffer was created to ensure the
    ;; correct encoding was used, or the user was warned, so any
    ;; non-conformity here is deliberate on the part of the user.
    'undecided))

(setq set-auto-coding-function 'set-auto-coding)

;;; mule-cmds.el, files.el, subr-x.el, verbatim

(defun coding-system-change-text-conversion (coding-system coding)
  "Return a coding system which differs from CODING-SYSTEM in text conversion.
The returned coding system converts text by CODING
but end-of-line as the same way as CODING-SYSTEM.
If CODING is nil, the returned coding system detects
how text is formatted automatically while decoding."
  (let ((eol-type (coding-system-eol-type coding-system)))
    (coding-system-change-eol-conversion
     (if coding coding 'undecided)
     (if (numberp eol-type) (aref [unix dos mac] eol-type)))))

(defun set-auto-mode-1 ()
  "Find the -*- spec in the buffer.
Call with point at the place to start searching from.
If one is found, set point to the beginning and return the position
of the end.  Otherwise, return nil; may change point.
The variable `inhibit-local-variables-regexps' can cause a -*- spec to
be ignored; but `enable-local-variables' and `local-enable-local-variables'
have no effect."
  (let (beg end)
    (and
     ;; Don't look for -*- if this file name matches any
     ;; of the regexps in inhibit-local-variables-regexps.
     (not (inhibit-local-variables-p))
     (search-forward "-*-" (line-end-position
                            ;; If the file begins with "#!"  (exec
                            ;; interpreter magic), look for mode frobs
                            ;; in the first two lines.  You cannot
                            ;; necessarily put them in the first line
                            ;; of such a file without screwing up the
                            ;; interpreter invocation.  The same holds
                            ;; for '\" in man pages (preprocessor
                            ;; magic for the `man' program).
                            (and (looking-at file-auto-mode-skip) 2))
                     t)
     (progn
       (skip-chars-forward " \t")
       (setq beg (point))
       (search-forward "-*-" (line-end-position) t))
     (progn
       (forward-char -3)
       (skip-chars-backward " \t")
       (setq end (point))
       (goto-char beg)
       end))))

(defun string-limit (string length &optional end coding-system)
  "Return a substring of STRING that is (up to) LENGTH characters long.
If STRING is shorter than or equal to LENGTH characters, return the
entire string unchanged.

If STRING is longer than LENGTH characters, return a substring
consisting of the first LENGTH characters of STRING.  If END is
non-nil, return the last LENGTH characters instead.

If CODING-SYSTEM is non-nil, STRING will be encoded before
limiting, and LENGTH is interpreted as the number of bytes to
limit the string to.  The result will be a unibyte string that is
shorter than LENGTH, but will not contain \"partial\"
characters (or glyphs), even if CODING-SYSTEM encodes characters
with several bytes per character.  If the coding system specifies
prefix like the byte order mark (aka \"BOM\") or a shift-in sequence,
their bytes will be normally counted as part of LENGTH.  This is
the case, for instance, with `utf-16'.  If this isn't desired, use a
coding system that doesn't specify a BOM, like `utf-16le' or `utf-16be'.

When shortening strings for display purposes,
`truncate-string-to-width' is almost always a better alternative
than this function."
  (declare (important-return-value t))
  (unless (natnump length)
    (signal 'wrong-type-argument (list 'natnump length)))
  (if coding-system
      ;; The previous implementation here tried to encode char by
      ;; char, and then adding up the length of the encoded octets,
      ;; but that's not reliably in the presence of BOM marks and
      ;; ISO-2022-CN which may add charset designations at the
      ;; start/end of each encoded char (which we don't want).  So
      ;; iterate (with a binary search) instead to find the desired
      ;; length.
      (let* ((glyphs (string-glyph-split string))
             (nglyphs (length glyphs))
             (too-long (1+ nglyphs))
             (stop (max (/ nglyphs 2) 1))
             (gap stop)
             candidate encoded found candidate-stop)
        ;; We're returning the end of the string.
        (when end
          (setq glyphs (nreverse glyphs)))
        (while (and (not found)
                    (< stop too-long))
          (setq encoded
                (encode-coding-string (string-join (seq-take glyphs stop))
                                      coding-system))
          (cond
           ((= (length encoded) length)
            (setq found encoded
                  candidate-stop stop))
           ;; Too long; try shortening.
           ((> (length encoded) length)
            (setq too-long stop
                  stop (max (- stop gap) 1)))
           ;; Too short; try lengthening.
           (t
            (setq candidate encoded
                  candidate-stop stop)
            (setq stop
                  (if (>= stop nglyphs)
                      too-long
                    (min (+ stop gap) nglyphs)))))
          (setq gap (max (/ gap 2) 1)))
        (cond
         ((not (or found candidate))
          "")
         ;; We're returning the end, so redo the encoding.
         (end
          (encode-coding-string
           (string-join (nreverse (seq-take glyphs candidate-stop)))
           coding-system))
         (t
          (or found candidate))))
    ;; Char-based version.
    (cond
     ((<= (length string) length) string)
     (end (substring string (- (length string) length)))
     (t (substring string 0 length)))))

(defvar inhibit-local-variables-regexps
  '("\\.tar\\'" "\\.t[bg]z\\'"
    "\\.arc\\'" "\\.zip\\'" "\\.lzh\\'" "\\.lha\\'"
    "\\.zoo\\'" "\\.[jew]ar\\'" "\\.xpi\\'" "\\.rar\\'"
    "\\.7z\\'"
    "\\.sx[dmicw]\\'" "\\.odt\\'"
    "\\.diff\\'" "\\.patch\\'"
    "\\.tiff?\\'" "\\.gif\\'" "\\.png\\'" "\\.jpe?g\\'")
  "List of regexps matching file names in which to ignore local variables.
This includes `-*-' lines as well as trailing \"Local Variables\" sections.
Files matching this list are typically binary file formats.
They may happen to contain sequences that look like local variable
specifications, but are not really, or they may be containers for
member files with their own local variable sections, which are
not appropriate for the containing file.
The function `inhibit-local-variables-p' uses this.")

(defvar auto-mode-interpreter-regexp
  (concat
   "#![ \t]*"
   ;; Optional group 1: env(1) invocation.
   "\\("
   "[^ \t\n]*/bin/env[ \t]*"
   ;; Within group 1: possible -S/--split-string and environment
   ;; adjustments.
   "\\(?:"
   ;; -S/--split-string
   "\\(?:-[0a-z]*S[ \t]*\\|--split-string=\\)"
   ;; More env arguments.
   "\\(?:-[^ \t\n]+[ \t]+\\)*"
   ;; Interpreter environment modifications.
   "\\(?:[^ \t\n]+=[^ \t\n]*[ \t]+\\)*"
   "\\)?"
   "\\)?"
   ;; Group 2: interpreter.
   "\\([^ \t\n]+\\)")
  "Regexp matching interpreters, for file mode determination.
This regular expression is matched against the first line of a file
to determine the file's mode in `set-auto-mode'.  If it matches, the file
is assumed to be interpreted by the interpreter matched by the second group
of the regular expression.  The mode is then determined as the mode
associated with that interpreter in `interpreter-mode-alist'.")

(defvar inhibit-local-variables-suffixes nil
  "List of regexps matching suffixes to remove from file names.
The function `inhibit-local-variables-p' uses this: when checking
a file name, it first discards from the end of the name anything that
matches one of these regexps.")

(defun inhibit-local-variables-p ()
  "Return non-nil if file local variables should be ignored.
This checks the file (or buffer) name against `inhibit-local-variables-regexps'
and `inhibit-local-variables-suffixes'.  If
`inhibit-local-variables-ignore-case' is non-nil, this ignores case."
  (let ((temp inhibit-local-variables-regexps)
	(name (if buffer-file-name
		  (file-name-sans-versions buffer-file-name)
		(buffer-name)))
	(case-fold-search inhibit-local-variables-ignore-case))
    (while (let ((sufs inhibit-local-variables-suffixes))
	     (while (and sufs (not (string-match (car sufs) name)))
	       (setq sufs (cdr sufs)))
	     sufs)
      (setq name (substring name 0 (match-beginning 0))))
    (while (and temp
		(not (string-match (car temp) name)))
      (setq temp (cdr temp)))
    temp))

(defvar file-auto-mode-skip "^\\(#!\\|'\\\\\"\\)"
  "Regexp of lines to skip when looking for file-local settings.
If the first line matches this regular expression, then the -*-...-*- file-
local settings will be consulted on the second line instead of the first.")

(defvar inhibit-local-variables-ignore-case t
  "Non-nil means `inhibit-local-variables-p' ignores case.")

