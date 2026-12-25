;;; emacs-eglot.el --- Minimal Emacs Eglot setup for `java-analyzer'  -*- lexical-binding: t; -*-

;; Works out of the box with Emacs 29+ built-in `eglot'.

(require 'cl-lib)

(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               `((java-mode java-ts-mode) .
                 ,(lambda (&rest _)
                    (let ((java-home (getenv "JAVA_HOME")))
                      `("java-analyzer"
                        :initializationOptions
                        (:enableLombok t
                         :enableJavacDiagnostics t
                         :enableLiveJavac t
                         :javacIdleTimeoutSecs 300
                         :enableInlayHints t
                         :maxJavacHeapMb 256
                         :formatMaxLineLength 120
                         ,@(when (and java-home (not (string-empty-p java-home)))
                             `(:javaHome ,java-home)))))))))

;; Auto-start Eglot for Java files (skip cached external JDK/JAR sources)
(defun java-analyzer-eglot-ensure ()
  (when (and buffer-file-name
             (not (string-match-p "java-analyzer/\\(sources\\|jdk-sources\\|stubs\\)/"
                                  buffer-file-name)))
    (eglot-ensure)))

(add-hook 'java-mode-hook #'java-analyzer-eglot-ensure)
(add-hook 'java-ts-mode-hook #'java-analyzer-eglot-ensure)

;; Protect materialized external JDK/Maven sources from accidental edits
(add-hook 'find-file-hook
          (lambda ()
            (when (and buffer-file-name
                       (string-match-p "java-analyzer/\\(sources\\|jdk-sources\\|stubs\\)/"
                                       (file-truename buffer-file-name)))
              (read-only-mode 1))))

;; Optional: MyBatis XML -> Java jump inside `nxml-mode'
(defun java-analyzer-mybatis-jump ()
  "Jump between MyBatis `*Mapper.xml' SQL statements and Java Mapper interface methods."
  (interactive)
  (if (and buffer-file-name (string-suffix-p ".xml" buffer-file-name))
      (let* ((server (cl-find-if (lambda (s)
                                   (and (jsonrpc-running-p s)
                                        (or (memq 'java-mode (eglot--major-modes s))
                                            (memq 'java-ts-mode (eglot--major-modes s)))))
                                 (apply #'append (hash-table-values eglot--servers-by-project))))
             (res (and server
                       (eglot-execute server
                                      (list :command "java-analyzer.mybatisJump"
                                            :arguments (vector (eglot-path-to-uri buffer-file-name)
                                                               (1- (line-number-at-pos))))))))
        (if-let* ((path (plist-get res :path))
                  (line (plist-get res :line)))
            (progn
              (xref-push-marker-stack)
              (find-file path)
              (goto-char (point-min))
              (forward-line line)
              (recenter))
          (message "No matching Java Mapper method found")))
    (call-interactively #'eglot-find-implementation)))
