//! Where a shell command sends its trainer. The single owner of that decision:
//! both parsers call `classify_bash_command`.

use std::sync::LazyLock;

use regex::Regex;

use crate::types::AgentActivity;

/// Write-oriented git subcommands, matched anywhere in the command (covers
/// `git add … && git commit …`, `cd repo && git push`, heredoc'd commits, etc.).
/// Read-only subcommands like `git status`/`log`/`diff` deliberately fall through
/// to the shell classifier below, which leaves them on Nugget Bridge.
pub static GIT_COMMAND_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)git\s+(commit|push|merge|rebase|cherry-pick)(?-u:\b)")
        .expect("valid regex")
});

/// The `gh` verbs that publish something, in the `gh <group> <verb>` slot —
/// `gh pr create`, `gh issue comment`, `gh release upload`. These are the same
/// kind of act as a `git push`, so they share the flower bed.
///
/// Split write-from-read exactly as `git` is: `gh pr view`/`list`/`checks`/`diff`
/// are polling, and an agent watching CI shouldn't be parked on the flower bed
/// for the ten minutes it takes.
const GH_WRITE_VERBS: &[&str] = &[
    "create", "merge", "close", "reopen", "comment", "review", "edit", "delete", "ready",
    "publish", "upload", "fork", "rename", "sync",
];

/// Commands whose whole job is to read or search the filesystem. An agent running
/// these is doing the same work as the Read/Grep/Glob tools — it just went through
/// a shell to do it — so it belongs in the Trade House, not on Nugget Bridge.
const READ_COMMANDS: &[&str] = &[
    // read a file
    "cat", "bat", "head", "tail", "less", "more", "nl", "xxd", "strings",
    // search inside files
    "grep", "egrep", "fgrep", "rg", "ag", "ack", // find files
    "find", "fd", "locate", "ls", "tree", // inspect / slice what was read
    "awk", "cut", "sort", "uniq", "wc", "column", "jq", "yq", "diff", "cmp", "stat", "file",
    "realpath", "readlink", "basename", "dirname",
];

/// Commands that neither read nor mutate anything interesting. They're allowed to
/// appear alongside a read without demoting it (`cd repo && grep …`, `cat a; echo
/// ---; cat b`), but on their own they don't make a command a read.
const NEUTRAL_COMMANDS: &[&str] = &["cd", "echo", "printf", "pwd", "true", ":"];

/// Prefixes that wrap another command; skip them and classify what follows.
const COMMAND_PREFIXES: &[&str] = &["time", "command", "builtin", "nohup", "exec", "!"];

/// Redirect targets that discard or re-point a stream rather than writing a file.
const NON_FILE_TARGETS: &[&str] = &["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"];

/// `find`/`fd` are only searches until they're told to run something on what they
/// found — `find . -name '*.tmp' -exec rm {} +` deletes files.
const FIND_ACTION_FLAGS: &[&str] = &[
    "-exec",
    "-execdir",
    "-ok",
    "-okdir",
    "-delete",
    "-x",
    "--exec",
    "-X",
    "--exec-batch",
];

/// Split a command line into pipeline/list segments on unquoted `|`, `||`, `&&`,
/// `;`, `&` and newlines. Quote-aware because separators inside a pattern are
/// routine — `grep -E 'foo|bar' src` is one segment, not two.
fn split_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];

        if let Some(q) = quote {
            current.push(ch);
            if ch == '\\' && q == '"' {
                if let Some(&next) = chars.get(i + 1) {
                    current.push(next);
                }
                i += 1;
            } else if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current.push(ch);
            i += 1;
            continue;
        }

        if ch == '\\' {
            current.push(ch);
            if let Some(&next) = chars.get(i + 1) {
                current.push(next);
            }
            i += 2;
            continue;
        }

        // `2>&1` duplicates a file descriptor — that `&` isn't a separator.
        if ch == '&' && current.trim_end().ends_with('>') {
            current.push(ch);
            i += 1;
            continue;
        }

        if ch == '|' || ch == '&' || ch == ';' || ch == '\n' {
            segments.push(std::mem::take(&mut current));
            if (ch == '|' || ch == '&') && chars.get(i + 1) == Some(&ch) {
                i += 1;
            }
            i += 1;
            continue;
        }

        current.push(ch);
        i += 1;
    }

    segments.push(current);
    segments
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Split a segment into words, keeping quoted runs together.
fn tokenize(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];

        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }

        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            i += 1;
            continue;
        }

        if ch == '\\' {
            if let Some(&next) = chars.get(i + 1) {
                current.push(next);
            }
            i += 2;
            continue;
        }

        if ch == ' ' || ch == '\t' {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            i += 1;
            continue;
        }

        current.push(ch);
        i += 1;
    }

    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// `NAME=value` in front of a command.
fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct Command {
    name: String,
    args: Vec<String>,
}

/// The executable a segment runs, plus its arguments. `None` when unrecognisable.
fn command_of(segment: &str) -> Option<Command> {
    let tokens = tokenize(segment);

    // Skip grouping punctuation, env assignments and wrapper commands.
    let start = tokens.iter().position(|token| {
        let token = token.as_str();
        !(matches!(token, "(" | "{" | "!")
            || is_env_assignment(token)
            || COMMAND_PREFIXES.contains(&token))
    })?;

    // `/usr/bin/grep` and `(grep` both name grep.
    let name = tokens[start]
        .trim_start_matches('(')
        .rsplit('/')
        .next()
        .unwrap_or("");
    if name.is_empty() {
        return None;
    }
    Some(Command {
        name: name.to_string(),
        args: tokens[start + 1..].to_vec(),
    })
}

/// True when the segment redirects stdout/stderr into a real file. `2>/dev/null`
/// and `2>&1` are everyday companions to a grep and don't count; `> out.txt` does.
fn writes_to_file(segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    let mut quote: Option<char> = None;

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];

        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '\\' {
            i += 2;
            continue;
        }
        if ch != '>' {
            i += 1;
            continue;
        }

        // Consume `>>` (append) and any following whitespace, then read the target.
        let mut j = i + 1;
        if chars.get(j) == Some(&'>') {
            j += 1;
        }
        while matches!(chars.get(j), Some(' ' | '\t')) {
            j += 1;
        }
        if chars.get(j) == Some(&'&') {
            i = j + 1;
            continue; // fd duplication: 2>&1
        }
        let rest: String = chars[j.min(chars.len())..].iter().collect();
        match tokenize(&rest).first() {
            Some(target) if NON_FILE_TARGETS.contains(&target.as_str()) => {}
            _ => return true,
        }
        i = j + 1;
    }

    false
}

/// True when the segment is a `gh` call that publishes something. Only the verb
/// slot counts: `gh pr list --search create` mentions a write verb but is a read.
fn is_gh_write(command: &Command) -> bool {
    if command.name != "gh" {
        return false;
    }
    command
        .args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .nth(1)
        .is_some_and(|verb| GH_WRITE_VERBS.contains(&verb.as_str()))
}

fn is_find_with_action(command: &Command) -> bool {
    if command.name != "find" && command.name != "fd" {
        return false;
    }
    command
        .args
        .iter()
        .any(|a| FIND_ACTION_FLAGS.contains(&a.as_str()))
}

/// `sed`/`perl` edit files in place when given `-i`; otherwise they only read.
fn is_in_place_edit(command: &Command) -> bool {
    if command.name != "sed" && command.name != "perl" {
        return false;
    }
    command
        .args
        .iter()
        .any(|a| a == "-i" || (a.starts_with("-i") && !a.starts_with("-i=")) || a == "--in-place")
}

/// Classify a shell command into the place its trainer should walk to.
///
/// Agents do a large share of their reading and searching through Bash rather
/// than the Read/Grep/Glob tools (`cat`, `sed -n`, `grep -rn`, `find`), and
/// sending all of that to the bash slot left the reading one empty. A command
/// counts as reading only when *every* segment is a read or a neutral chore and
/// nothing redirects into a file — so `grep x src | head` reads, while
/// `grep x src > out` or `cat f | xargs rm` stay generic shell work.
///
/// Publishing outranks both: a write-oriented `git` or `gh` anywhere in the
/// chain sends the trainer to the flower bed.
pub fn classify_bash_command(command: &str) -> AgentActivity {
    if GIT_COMMAND_PATTERN.is_match(command) {
        return AgentActivity::Git;
    }

    let segments: Vec<(String, Option<Command>)> = split_segments(command)
        .into_iter()
        .map(|segment| {
            let parsed = command_of(&segment);
            (segment, parsed)
        })
        .collect();
    if segments.is_empty() {
        return AgentActivity::Bash;
    }

    // Publishing wins wherever it appears in a chain, the same way the git pattern
    // does — `bun test && gh pr create` ends at the flower bed, not the bridge.
    if segments
        .iter()
        .any(|(_, parsed)| parsed.as_ref().is_some_and(is_gh_write))
    {
        return AgentActivity::Git;
    }

    let mut saw_read = false;
    for (segment, parsed) in &segments {
        if writes_to_file(segment) {
            return AgentActivity::Bash;
        }
        let Some(parsed) = parsed else {
            return AgentActivity::Bash;
        };

        if is_find_with_action(parsed) {
            return AgentActivity::Bash;
        }

        let name = parsed.name.as_str();
        if READ_COMMANDS.contains(&name) {
            saw_read = true;
            continue;
        }
        if name == "sed" && !is_in_place_edit(parsed) {
            saw_read = true;
            continue;
        }
        if NEUTRAL_COMMANDS.contains(&name) {
            continue;
        }

        return AgentActivity::Bash;
    }

    if saw_read {
        AgentActivity::Reading
    } else {
        AgentActivity::Bash
    }
}
