//! Small shell lexer shared by approval rules and the bash reviewer.
//!
//! It is not a full shell parser. It splits a command line into segments on
//! unquoted control operators and unquotes words while recording whether a
//! word contained an unquoted expansion or glob. Approval rule matching and
//! the read-only fast path use the strict form, which refuses anything that
//! cannot be proven literal.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellWord {
    /// Word text with quotes removed.
    pub text: String,
    /// Unquoted glob or brace-expansion characters were present.
    pub glob: bool,
    /// Unquoted `$` or backtick expansion was present.
    pub expansion: bool,
}

/// Forgiving split into segments and words. Unbalanced quotes keep the
/// remainder of the line as part of the current word.
pub fn split_shell_segments(command: &str) -> Vec<Vec<ShellWord>> {
    lex(command, false).unwrap_or_default()
}

/// Segments joined back into plain text, one string per segment.
pub fn split_shell_segment_texts(command: &str) -> Vec<String> {
    split_shell_segments(command)
        .into_iter()
        .map(|words| {
            words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|segment| !segment.trim().is_empty())
        .collect()
}

/// Strict form: exactly one simple command whose words are all literal.
/// Returns `None` for chained commands, substitutions, globs, redirections,
/// comments or malformed quoting.
pub fn literal_shell_words(command: &str) -> Option<Vec<String>> {
    let segments = lex(command, true)?;
    let mut iter = segments.into_iter();
    let words = iter.next()?;
    if iter.next().is_some() || words.is_empty() {
        return None;
    }
    Some(words.into_iter().map(|word| word.text).collect())
}

fn lex(command: &str, strict: bool) -> Option<Vec<Vec<ShellWord>>> {
    let mut segments: Vec<Vec<ShellWord>> = Vec::new();
    let mut words: Vec<ShellWord> = Vec::new();
    let mut word: Option<ShellWord> = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                let w = word.get_or_insert_with(ShellWord::default);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(other) => w.text.push(other),
                        None => {
                            if strict {
                                return None;
                            }
                            break;
                        }
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(ShellWord::default);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(next @ ('"' | '\\' | '$' | '`')) => w.text.push(next),
                            Some(next) => {
                                w.text.push('\\');
                                w.text.push(next);
                            }
                            None => {
                                if strict {
                                    return None;
                                }
                                break;
                            }
                        },
                        Some(other @ ('$' | '`')) => {
                            if strict {
                                return None;
                            }
                            w.expansion = true;
                            w.text.push(other);
                        }
                        Some(other) => w.text.push(other),
                        None => {
                            if strict {
                                return None;
                            }
                            break;
                        }
                    }
                }
            }
            '\\' => {
                let w = word.get_or_insert_with(ShellWord::default);
                match chars.next() {
                    Some(next) => w.text.push(next),
                    None => {
                        if strict {
                            return None;
                        }
                        w.text.push('\\');
                    }
                }
            }
            ' ' | '\t' => flush_word(&mut words, &mut word),
            ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | '`' => {
                if strict {
                    return None;
                }
                flush_word(&mut words, &mut word);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            '>' | '<' => {
                if strict {
                    return None;
                }
                word.get_or_insert_with(ShellWord::default).text.push(ch);
            }
            '$' => {
                if strict {
                    return None;
                }
                let w = word.get_or_insert_with(ShellWord::default);
                w.expansion = true;
                w.text.push(ch);
            }
            '*' | '?' | '[' | ']' | '{' | '}' => {
                if strict {
                    return None;
                }
                let w = word.get_or_insert_with(ShellWord::default);
                w.glob = true;
                w.text.push(ch);
            }
            '#' if word.is_none() => {
                if strict {
                    return None;
                }
                word.get_or_insert_with(ShellWord::default).text.push(ch);
            }
            other => word.get_or_insert_with(ShellWord::default).text.push(other),
        }
    }
    flush_word(&mut words, &mut word);
    if !words.is_empty() {
        segments.push(words);
    }
    Some(segments)
}

fn flush_word(words: &mut Vec<ShellWord>, word: &mut Option<ShellWord>) {
    if let Some(word) = word.take() {
        words.push(word);
    }
}

/// True when a sed program contains a `w`/`W` (write) or `e` (execute) command.
pub fn sed_script_writes(script: &str) -> bool {
    for statement in script.split([';', '\n']) {
        let mut rest = statement.trim_start();
        // Skip leading addresses: digits, `$`, `/regex/`, `\cregexc`, `+N`, `~N`.
        loop {
            rest = rest.trim_start_matches([' ', '\t', '!', ',']);
            if let Some(after) = rest.strip_prefix('$') {
                rest = after;
            } else if let Some(after) = rest.strip_prefix('/') {
                match after.find('/') {
                    Some(end) => rest = &after[end + 1..],
                    None => break,
                }
            } else if rest.starts_with('\\') {
                let mut chars = rest.chars();
                let _ = chars.next();
                let Some(delim) = chars.next() else { break };
                match rest[2..].find(delim) {
                    Some(end) => rest = &rest[2 + end + 1..],
                    None => break,
                }
            } else {
                let digits = rest.len()
                    - rest
                        .trim_start_matches(|ch: char| {
                            ch.is_ascii_digit() || ch == '+' || ch == '~'
                        })
                        .len();
                if digits == 0 {
                    break;
                }
                rest = &rest[digits..];
            }
        }
        if rest.starts_with(['w', 'W', 'e']) {
            return true;
        }
    }
    false
}

/// The shell binary and arguments used to run `command`.
///
/// Unix runs `/bin/bash -lc`. Windows prefers Git Bash when it is installed so
/// POSIX commands keep working, and falls back to `cmd.exe /C`.
#[cfg(not(windows))]
pub fn shell_invocation(command: &str) -> (std::path::PathBuf, Vec<String>) {
    (
        std::path::PathBuf::from("/bin/bash"),
        vec!["-lc".to_string(), command.to_string()],
    )
}

/// See the Unix variant for the contract.
#[cfg(windows)]
pub fn shell_invocation(command: &str) -> (std::path::PathBuf, Vec<String>) {
    let candidates = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ];
    for candidate in candidates {
        if std::path::Path::new(candidate).is_file() {
            return (
                std::path::PathBuf::from(candidate),
                vec!["-lc".to_string(), command.to_string()],
            );
        }
    }
    (
        std::path::PathBuf::from("cmd.exe"),
        vec!["/C".to_string(), command.to_string()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_mode_refuses_anything_not_literal() {
        assert_eq!(
            literal_shell_words("git status --short"),
            Some(vec![
                "git".to_string(),
                "status".to_string(),
                "--short".to_string()
            ])
        );
        assert_eq!(
            literal_shell_words("echo 'a b' \"c d\""),
            Some(vec![
                "echo".to_string(),
                "a b".to_string(),
                "c d".to_string()
            ])
        );
        for command in [
            "echo a && echo b",
            "echo a; echo b",
            "echo a | cat",
            "echo $(date)",
            "echo `date`",
            "echo $HOME",
            "ls *.rs",
            "ls {a,b}",
            "echo hi > out",
            "echo hi < in",
            "echo hi # comment",
            "echo 'unterminated",
            "echo \"unterminated",
            "",
        ] {
            assert!(
                literal_shell_words(command).is_none(),
                "should be refused: {command}"
            );
        }
    }

    #[test]
    fn forgiving_mode_splits_segments_and_concatenates_quoted_parts() {
        let segments = split_shell_segments("rm -rf \"$HOME\"/* && ls -la");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0][2].text, "$HOME/*");
        assert!(segments[0][2].expansion);
        assert!(segments[0][2].glob);
        assert_eq!(segments[1][0].text, "ls");

        let segments = split_shell_segments("bash -c 'rm -rf /'");
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0][2].text, "rm -rf /");
    }

    #[test]
    fn sed_write_and_execute_commands_are_detected() {
        assert!(sed_script_writes("1w /tmp/x"));
        assert!(sed_script_writes("w out.txt"));
        assert!(sed_script_writes("$w out.txt"));
        assert!(sed_script_writes("/pat/w out.txt"));
        assert!(sed_script_writes("1e id"));
        for script in ["s/a/b/g", "1,80p", "1,10d", "/x/d", "s/a/word/g"] {
            assert!(!sed_script_writes(script), "should be clean: {script}");
        }
    }
}
