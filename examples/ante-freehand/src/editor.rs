//! Resolve and run the user's external editor on a temporary prompt file.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// Resolve the editor command from `$VISUAL`, then `$EDITOR`, else a platform default.
pub fn resolve_editor_command() -> String {
    resolve_editor_from(env::var("VISUAL").ok(), env::var("EDITOR").ok())
}

fn resolve_editor_from(visual: Option<String>, editor: Option<String>) -> String {
    for candidate in [visual, editor].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if cfg!(windows) { "notepad".to_string() } else { "vi".to_string() }
}

/// Split an editor command string into program and arguments, handling quotes.
pub fn split_command(input: &str) -> Result<(String, Vec<String>), String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        current.push(chars.next().unwrap());
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                token_started = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() => {
                if token_started {
                    parts.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            _ => {
                token_started = true;
                current.push(ch);
            }
        }
    }

    if in_single || in_double {
        return Err("unclosed quote in editor command".to_string());
    }
    if token_started {
        parts.push(current);
    }
    if parts.is_empty() {
        return Err("editor command is empty".to_string());
    }
    let program = parts.remove(0);
    Ok((program, parts))
}

fn unique_temp_path() -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let pid = std::process::id();
    env::temp_dir().join(format!("ante-freehand-prompt-{pid}-{nanos}.md"))
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Write `initial` to a temporary `.md` file, launch the external editor, and
/// return the edited text when the editor exits cleanly.
pub fn edit_in_external_editor(initial: &str) -> Result<String, String> {
    let cmd_str = resolve_editor_command();
    edit_with_command(&cmd_str, initial)
}

pub fn edit_with_command(cmd_str: &str, initial: &str) -> Result<String, String> {
    let (program, args) = split_command(cmd_str)?;
    let path = unique_temp_path();
    let guard = TempFileGuard(path.clone());
    fs::write(&guard.0, initial).map_err(|e| format!("failed to write temp file: {e}"))?;

    run_editor_process(&program, &args, &guard.0)?;

    let contents =
        fs::read_to_string(&guard.0).map_err(|e| format!("failed to read temp file: {e}"))?;
    Ok(strip_trailing_newline(contents))
}

fn run_editor_process(program: &str, args: &[String], path: &Path) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .arg(path)
        .status()
        .map_err(|e| format_spawn_error(program, e))?;
    if !status.success() {
        return Err(format!("editor `{program}` exited with status {status}"));
    }
    Ok(())
}

fn format_spawn_error(program: &str, err: io::Error) -> String {
    format!("failed to start editor `{program}`: {err}")
}

fn strip_trailing_newline(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_visual_before_editor_and_skips_blank() {
        assert_eq!(
            resolve_editor_from(Some("code --wait".into()), Some("vim".into())),
            "code --wait"
        );
        assert_eq!(resolve_editor_from(Some("   ".into()), Some("nvim".into())), "nvim");
        assert_eq!(
            resolve_editor_from(None, Some("".into())),
            if cfg!(windows) { "notepad" } else { "vi" }
        );
    }

    #[test]
    fn splits_quoted_and_flag_editor_commands() {
        let (prog, args) = split_command("code --wait --new-window").unwrap();
        assert_eq!(prog, "code");
        assert_eq!(args, vec!["--wait", "--new-window"]);

        let (prog, args) = split_command("\"/usr/local/bin/my editor\" -f 'arg one'").unwrap();
        assert_eq!(prog, "/usr/local/bin/my editor");
        assert_eq!(args, vec!["-f", "arg one"]);
    }

    #[test]
    fn rejects_unclosed_quote() {
        assert!(split_command("vim \"unterminated").is_err());
    }

    #[test]
    fn strips_only_one_trailing_newline() {
        assert_eq!(strip_trailing_newline("hello\n".into()), "hello");
        assert_eq!(strip_trailing_newline("hello\r\n".into()), "hello");
        assert_eq!(strip_trailing_newline("a\nb\n".into()), "a\nb");
    }

    #[cfg(unix)]
    #[test]
    fn edits_file_with_non_interactive_command() {
        let result = edit_with_command("sh -c 'printf \"edited prompt\\n\" > \"$1\"' _", "old")
            .expect("editor command should succeed");
        assert_eq!(result, "edited prompt");
    }
}
