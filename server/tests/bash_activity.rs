//! Where a shell command sends its trainer (`parsers::bash_activity`).

use pokeagent_server::parsers::bash_activity::classify_bash_command;
use pokeagent_server::types::AgentActivity::{self, Bash, Git, Reading};

#[track_caller]
fn check(cases: &[(&str, AgentActivity)]) {
    for &(command, expected) in cases {
        assert_eq!(
            classify_bash_command(command),
            expected,
            "command: {command:?}"
        );
    }
}

// describe('classifyBashCommand')

#[test]
fn sends_file_reads_to_the_library() {
    check(&[
        ("cat server/src/types.ts", Reading),
        ("head -50 README.md", Reading),
        ("sed -n '1,50p' src/index.ts", Reading),
    ]);
}

#[test]
fn sends_searches_and_globs_to_the_library() {
    check(&[
        ("grep -rn 'foo' src", Reading),
        ("rg --files-with-matches TODO", Reading),
        ("find . -name '*.ts'", Reading),
        ("ls -la client/src", Reading),
    ]);
}

#[test]
fn handles_the_full_pipeline_not_just_the_first_command() {
    check(&[
        ("grep -rn 'x' src | head -30", Reading),
        ("cat a.ts; echo ---; cat b.ts", Reading),
        ("cd server && grep -rn 'x' src", Reading),
        ("find . -name \"*.ts\" | wc -l", Reading),
    ]);
}

#[test]
fn does_not_split_on_separators_inside_quotes() {
    check(&[
        ("grep -E 'foo|bar' src/index.ts", Reading),
        ("grep -rn \"a && b\" src", Reading),
    ]);
}

#[test]
fn tolerates_stderr_redirects_and_fd_duplication() {
    check(&[
        ("grep -rn foo src 2>/dev/null", Reading),
        ("cat missing.txt 2>&1 | head -5", Reading),
    ]);
}

#[test]
fn stays_at_the_arena_when_any_part_of_the_command_is_not_a_read() {
    check(&[
        ("bun test", Bash),
        ("npm run build", Bash),
        ("find . -name '*.tmp' -exec rm {} +", Bash),
        ("cat urls.txt | xargs curl -O", Bash),
        ("", Bash),
    ]);
}

#[test]
fn stays_at_the_arena_when_output_is_written_to_a_file() {
    check(&[
        ("grep -rn foo src > matches.txt", Bash),
        ("cat a.ts >> combined.ts", Bash),
        ("sed -i 's/a/b/' src/index.ts", Bash),
    ]);
}

#[test]
fn leaves_neutral_chores_alone_rather_than_calling_them_reads() {
    check(&[("cd /tmp", Bash), ("echo hello", Bash)]);
}

#[test]
fn routes_write_oriented_git_to_the_farm_read_only_git_to_the_arena() {
    check(&[
        ("git commit -m \"feat: x\"", Git),
        ("cd repo && git push", Git),
        ("git status", Bash),
        ("git log --oneline | head -20", Bash),
    ]);
}

#[test]
fn routes_publishing_gh_commands_to_the_farm() {
    check(&[
        ("gh pr create --base main --title \"x\"", Git),
        ("gh pr merge --squash", Git),
        ("gh issue comment 42 --body \"done\"", Git),
        ("gh release upload v1.0.0 dist.tgz", Git),
        ("bun test && gh pr create --fill", Git),
    ]);
}

#[test]
fn leaves_read_only_gh_commands_at_the_arena() {
    check(&[
        ("gh pr view 9", Bash),
        ("gh pr list", Bash),
        ("gh pr checks --watch", Bash),
        ("gh run list --limit 5", Bash),
        // A write verb outside the verb slot is not a write.
        ("gh pr list --search create", Bash),
    ]);
}

#[test]
fn reads_through_absolute_paths_and_env_prefixes() {
    check(&[
        ("/usr/bin/grep -rn foo src", Reading),
        ("LC_ALL=C grep -rn foo src", Reading),
    ]);
}
