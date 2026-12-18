//! Command template engine (PLAN §6.4).
//!
//! Pure functions: no database, no network, no tokio, no filesystem. The engine
//! renders the four per-agent templates (args, continue args, env, files) into
//! an argv vector, an environment list and a list of files to write into the
//! sandbox. Nothing here ever goes through a shell.
//!
//! Rules implemented (PLAN §6.4):
//!
//! - Placeholders: `{{prompt}}`, `{{model}}`, `{{base_url}}` (trailing `/`
//!   stripped), `{{openai_base_url}}` (`{{base_url}}` plus `/v1`, unless it
//!   already ends in `/v1`), `{{api_key}}`, `{{agent_key}}`, `{{home}}`,
//!   `{{workdir}}`, `{{cache}}`. An unknown or unclosed placeholder is an
//!   error, never an empty substitution (save-time validation, §6.4).
//! - Args: each line holds one or more arguments, split on whitespace, with
//!   quoting. Splitting happens *before* substitution, so a prompt containing
//!   spaces still lands in a single argument.
//! - Line dropping: a line that references a placeholder whose value is empty
//!   is dropped whole (args and env). Lines whose first non-whitespace
//!   character is `#` are comments; blank lines are skipped.
//! - Env: one `KEY=VALUE` per line, same dropping rules.
//! - Files: `@@ ~/path` or `@@ ./path` opens a file block that runs to the
//!   next `@@`. `~/` is the sandbox HOME, `./` the workdir. Absolute paths and
//!   `..` are rejected. File content substitutes placeholders but never drops
//!   lines.
//! - Continue args: a complete argv for the second turn, not an append. An
//!   effectively empty template means multi-turn is unsupported.
//!
//! Judgment calls the spec leaves open (each is covered by a test):
//!
//! - Quoting follows shell lexing without execution: single quotes are fully
//!   literal, inside double quotes `\` escapes only `"` and `\`, outside
//!   quotes `\` escapes any single character (including whitespace).
//!   Unterminated quotes and dangling backslashes are errors.
//! - Comment detection tolerates leading whitespace before `#`.
//! - Env keys must match `[A-Za-z_][A-Za-z0-9_]*`; values are verbatim text
//!   after the first `=` (no quote processing — there is no shell).
//! - File header paths also get placeholder substitution (so unknown
//!   placeholders error uniformly), then the result is validated. Interior
//!   `.` components are normalized away; everything that is not a plain path
//!   component is rejected.
//! - Any line starting with `@@` is a file header, so file content cannot
//!   contain a line starting with `@@`; non-comment content before the first
//!   header is an error.

use anyhow::{anyhow, bail, ensure, Result};
use std::path::{Component, Path, PathBuf};

/// Values backing the `{{placeholder}}` references of one scenario invocation.
///
/// `base_url` is the raw target base URL; the engine strips trailing slashes
/// for `{{base_url}}` and derives `{{openai_base_url}}` from it (§6.4). An
/// empty string means "no value" and triggers line dropping in args/env, e.g.
/// `agent_key` is empty when the agent has no Router agent key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateContext {
    /// Scenario prompt (`{{prompt}}`).
    pub prompt: String,
    /// Target model for the protocol under test (`{{model}}`).
    pub model: String,
    /// Target base URL, or the local tap address when tapping (`{{base_url}}`).
    pub base_url: String,
    /// Target API key (`{{api_key}}`).
    pub api_key: String,
    /// Router agent key (`{{agent_key}}`); empty when the agent has none.
    pub agent_key: String,
    /// Sandbox HOME path (`{{home}}`).
    pub home: String,
    /// Sandbox working directory (`{{workdir}}`).
    pub workdir: String,
    /// Shared cache directory for the agent (`{{cache}}`).
    pub cache: String,
}

impl TemplateContext {
    /// `{{base_url}}`: trailing slashes stripped (§6.4).
    fn normalized_base_url(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    /// `{{openai_base_url}}`: base plus `/v1`, unless it already ends in `/v1`.
    /// Empty when the base is empty, so env/args lines referencing it are
    /// dropped instead of producing a bare `/v1`.
    fn openai_base_url(&self) -> String {
        let base = self.normalized_base_url();
        if base.is_empty() {
            String::new()
        } else if base.ends_with("/v1") {
            base.to_string()
        } else {
            format!("{base}/v1")
        }
    }

    /// Resolves a placeholder name. `None` means the placeholder is unknown
    /// and must be reported as an error; `Some("")` means the value is empty
    /// and triggers line dropping in args/env.
    fn lookup(&self, name: &str) -> Option<String> {
        match name {
            "prompt" => Some(self.prompt.clone()),
            "model" => Some(self.model.clone()),
            "base_url" => Some(self.normalized_base_url().to_string()),
            "openai_base_url" => Some(self.openai_base_url()),
            "api_key" => Some(self.api_key.clone()),
            "agent_key" => Some(self.agent_key.clone()),
            "home" => Some(self.home.clone()),
            "workdir" => Some(self.workdir.clone()),
            "cache" => Some(self.cache.clone()),
            _ => None,
        }
    }
}

/// Root directory a rendered file path is relative to (§6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileBase {
    /// `~/` — the sandbox HOME.
    Home,
    /// `./` — the sandbox working directory.
    Workdir,
}

/// One file to write into the sandbox before launching the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedFile {
    /// Which sandbox directory `path` is relative to.
    pub base: FileBase,
    /// Relative path inside `base`. Guaranteed to consist of plain components
    /// only: no `..`, no root, no interior `.`.
    pub path: PathBuf,
    /// File content after placeholder substitution.
    pub content: String,
}

impl RenderedFile {
    /// The path as written in the template, e.g. `~/.codex/config.toml`.
    pub fn display_path(&self) -> String {
        let prefix = match self.base {
            FileBase::Home => "~/",
            FileBase::Workdir => "./",
        };
        format!("{}{}", prefix, self.path.display())
    }
}

/// The four template sections of one agent, exactly as stored in the database
/// (`args_template`, `continue_template`, `env_template`, `files_template`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandTemplates {
    /// Argument template for the first turn.
    pub args: String,
    /// Complete argument template for the second turn. Effectively empty
    /// means multi-turn continuation is unsupported (§6.4).
    pub continue_args: String,
    /// Environment template, one `KEY=VALUE` per line.
    pub env: String,
    /// File template: `@@` blocks.
    pub files: String,
}

impl CommandTemplates {
    /// Renders all four sections with one context.
    pub fn render(&self, ctx: &TemplateContext) -> Result<RenderedCommand> {
        let argv = render_args(&self.args, ctx)?;
        let continue_argv = if template_has_content(&self.continue_args) {
            Some(render_args(&self.continue_args, ctx)?)
        } else {
            None
        };
        let env = render_env(&self.env, ctx)?;
        let files = render_files(&self.files, ctx)?;
        Ok(RenderedCommand {
            argv,
            continue_argv,
            env,
            files,
        })
    }

    /// Save-time validation (§6.4): renders with a dummy context in which
    /// every placeholder is non-empty, so format errors and unknown
    /// placeholders surface regardless of runtime values.
    pub fn validate(&self) -> Result<()> {
        let ctx = TemplateContext {
            prompt: "ping".to_string(),
            model: "validation-model".to_string(),
            base_url: "https://validation.invalid".to_string(),
            api_key: "validation-key".to_string(),
            agent_key: "validation-agent".to_string(),
            home: "/validation/home".to_string(),
            workdir: "/validation/work".to_string(),
            cache: "/validation/cache".to_string(),
        };
        self.render(&ctx)?;
        Ok(())
    }
}

/// Everything needed to launch one agent invocation, shell-free.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedCommand {
    /// Arguments for the first turn (the binary itself comes from the agent's
    /// configured absolute `binary_path`, not from the template).
    pub argv: Vec<String>,
    /// Complete arguments for the second turn; `None` when the continue
    /// template is effectively empty, meaning multi-turn is unsupported and
    /// the scenario is skipped (§6.4).
    pub continue_argv: Option<Vec<String>>,
    /// Environment entries in template order.
    pub env: Vec<(String, String)>,
    /// Files to write into the sandbox.
    pub files: Vec<RenderedFile>,
}

/// Whether a template has at least one effective line — anything that is not
/// blank and not a comment. Used to decide multi-turn support (§6.4).
pub fn template_has_content(template: &str) -> bool {
    template.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    })
}

/// A line is skipped when it is blank or a comment. Comments start with `#`
/// as the first non-whitespace character.
fn is_skippable_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

/// Result of substituting placeholders in one piece of text.
struct Substitution {
    text: String,
    /// True when at least one referenced placeholder resolved to an empty
    /// value. Args/env lines with this flag are dropped whole (§6.4).
    referenced_empty: bool,
}

/// Single-pass substitution of `{{name}}` references. Unknown names and
/// unclosed braces are errors; substituted values are never rescanned, so
/// prompt content cannot inject placeholders or quoting.
fn substitute(input: &str, ctx: &TemplateContext, what: &str) -> Result<Substitution> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut referenced_empty = false;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let close = after_open
            .find("}}")
            .ok_or_else(|| anyhow!("unclosed `{{{{` placeholder in {what}"))?;
        let name = after_open[..close].trim();
        let value = ctx.lookup(name).ok_or_else(|| {
            // `{{{{{}}}}}` in the format string renders as `{{<name>}}`.
            anyhow!(
                "unknown placeholder `{{{{{}}}}}` in {what}; known placeholders: \
                 prompt, model, base_url, openai_base_url, api_key, agent_key, home, workdir, cache",
                name
            )
        })?;
        if value.is_empty() {
            referenced_empty = true;
        }
        out.push_str(&value);
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    Ok(Substitution {
        text: out,
        referenced_empty,
    })
}

/// Renders the args template (§6.4): each line is split into tokens on
/// whitespace with shell-style quoting, *then* placeholders are substituted
/// per token, so values containing spaces stay inside one argument.
pub fn render_args(template: &str, ctx: &TemplateContext) -> Result<Vec<String>> {
    let mut argv = Vec::new();
    for (idx, line) in template.lines().enumerate() {
        let line_no = idx + 1;
        if is_skippable_line(line) {
            continue;
        }
        let tokens = split_args_line(line, line_no)?;
        let mut drop_line = false;
        let mut rendered = Vec::with_capacity(tokens.len());
        for token in &tokens {
            // Substitution errors (unknown/unclosed placeholders) are raised
            // even for lines that end up dropped: save-time validation must
            // catch them regardless of runtime values.
            let sub = substitute(token, ctx, &format!("args line {line_no}"))?;
            if sub.referenced_empty {
                drop_line = true;
            }
            rendered.push(sub.text);
        }
        if !drop_line {
            argv.extend(rendered);
        }
    }
    Ok(argv)
}

/// Shell-style word splitting without execution. Single quotes are fully
/// literal; inside double quotes `\` escapes only `"` and `\`; outside quotes
/// `\` escapes the next character verbatim. Quotes are removed during
/// splitting, concatenation joins adjacent pieces into one token.
fn split_args_line(line: &str, line_no: usize) -> Result<Vec<String>> {
    #[derive(PartialEq, Eq)]
    enum State {
        Unquoted,
        SingleQuoted,
        DoubleQuoted,
    }

    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut state = State::Unquoted;
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Unquoted => match c {
                c if c.is_ascii_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    state = State::SingleQuoted;
                    in_token = true;
                }
                '"' => {
                    state = State::DoubleQuoted;
                    in_token = true;
                }
                '\\' => match chars.next() {
                    Some(escaped) => {
                        current.push(escaped);
                        in_token = true;
                    }
                    None => bail!("line {line_no}: dangling backslash at end of line"),
                },
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
            State::SingleQuoted => match c {
                '\'' => state = State::Unquoted,
                c => current.push(c),
            },
            State::DoubleQuoted => match c {
                '"' => state = State::Unquoted,
                '\\' => match chars.peek().copied() {
                    Some(next @ ('"' | '\\')) => {
                        current.push(next);
                        chars.next();
                    }
                    // Shell-compatible: backslash before any other character
                    // inside double quotes is a literal backslash.
                    _ => current.push('\\'),
                },
                c => current.push(c),
            },
        }
    }

    ensure!(
        state == State::Unquoted,
        "line {line_no}: unterminated quote"
    );
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Renders the env template (§6.4): one `KEY=VALUE` per line, same dropping
/// rules as args. The key must be a conventional environment variable name;
/// the value is verbatim text after the first `=` with placeholders
/// substituted — no quote processing, because there is no shell.
pub fn render_env(template: &str, ctx: &TemplateContext) -> Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    for (idx, line) in template.lines().enumerate() {
        let line_no = idx + 1;
        if is_skippable_line(line) {
            continue;
        }
        let eq = line.find('=').ok_or_else(|| {
            anyhow!("line {line_no}: env entries must be `KEY=VALUE`, got `{line}`")
        })?;
        let key = &line[..eq];
        ensure!(
            is_valid_env_key(key),
            "line {line_no}: invalid env variable name `{key}` \
             (expected [A-Za-z_][A-Za-z0-9_]*)"
        );
        let sub = substitute(&line[eq + 1..], ctx, &format!("env line {line_no}"))?;
        if sub.referenced_empty {
            continue;
        }
        env.push((key.to_string(), sub.text));
    }
    Ok(env)
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Renders the files template (§6.4). Every line starting with `@@` opens a
/// new file block that runs to the next `@@` or end of template. Before the
/// first header, blank lines and comments are allowed; other content is an
/// error. File content is verbatim except placeholder substitution — no line
/// dropping, no comment handling.
pub fn render_files(template: &str, ctx: &TemplateContext) -> Result<Vec<RenderedFile>> {
    let mut files = Vec::new();
    // (base, path, content lines, header line number) of the open block.
    let mut open: Option<(FileBase, PathBuf, Vec<&str>, usize)> = None;

    for (idx, line) in template.lines().enumerate() {
        let line_no = idx + 1;
        if let Some(after_marker) = line.strip_prefix("@@") {
            if let Some((base, path, lines, header_line)) = open.take() {
                files.push(finish_file(base, path, &lines, header_line, ctx)?);
            }
            let spec = after_marker.trim();
            ensure!(
                !spec.is_empty(),
                "line {line_no}: file header `@@` must be followed by a path"
            );
            let sub = substitute(spec, ctx, &format!("file header at line {line_no}"))?;
            let (base, path) = parse_file_path(&sub.text, line_no)?;
            open = Some((base, path, Vec::new(), line_no));
        } else if let Some((_, _, lines, _)) = open.as_mut() {
            lines.push(line);
        } else if !is_skippable_line(line) {
            bail!(
                "line {line_no}: content outside a file block; \
                 files must start with `@@ ~/path` or `@@ ./path`"
            );
        }
    }
    if let Some((base, path, lines, header_line)) = open.take() {
        files.push(finish_file(base, path, &lines, header_line, ctx)?);
    }
    Ok(files)
}

fn finish_file(
    base: FileBase,
    path: PathBuf,
    lines: &[&str],
    header_line: usize,
    ctx: &TemplateContext,
) -> Result<RenderedFile> {
    let raw = lines.join("\n");
    let sub = substitute(&raw, ctx, &format!("file starting at line {header_line}"))?;
    Ok(RenderedFile {
        base,
        path,
        content: sub.text,
    })
}

/// Validates a file header path after substitution (§6.4): it must start
/// with `~/` (sandbox HOME) or `./` (workdir) and consist of plain relative
/// components only. Absolute paths and `..` are rejected, so the result can
/// never escape its base directory.
fn parse_file_path(spec: &str, line_no: usize) -> Result<(FileBase, PathBuf)> {
    let (base, rest) = if let Some(rest) = spec.strip_prefix("~/") {
        (FileBase::Home, rest)
    } else if let Some(rest) = spec.strip_prefix("./") {
        (FileBase::Workdir, rest)
    } else {
        bail!(
            "line {line_no}: file path must start with `~/` (sandbox home) or `./` (workdir), \
             got `{spec}`"
        );
    };
    let mut components = Vec::new();
    for component in Path::new(rest).components() {
        match component {
            Component::Normal(part) => components.push(part),
            Component::CurDir => {
                // Interior `.` is normalized away by `components()`; a leading
                // one (e.g. `~/./x`) is harmless and simply dropped.
            }
            Component::ParentDir => {
                bail!("line {line_no}: `..` is not allowed in file path `{spec}`")
            }
            Component::RootDir => {
                bail!("line {line_no}: absolute paths are not allowed (`{spec}`)")
            }
            Component::Prefix(_) => {
                bail!("line {line_no}: absolute paths are not allowed (`{spec}`)")
            }
        }
    }
    ensure!(
        !components.is_empty(),
        "line {line_no}: file path `{spec}` does not name a file"
    );
    Ok((base, components.iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> TemplateContext {
        TemplateContext {
            prompt: "Compute 384512 + 207733. Reply with the result only, digits only.".into(),
            model: "test-model-1".into(),
            base_url: "https://tap.local:19000/agent/claude-code".into(),
            api_key: "sk-test-key".into(),
            agent_key: "claude-code".into(),
            home: "/sandboxes/r1/c1/sc/home".into(),
            workdir: "/sandboxes/r1/c1/sc/work".into(),
            cache: "/cache/claude-code".into(),
        }
    }

    fn render_ok_args(template: &str) -> Vec<String> {
        render_args(template, &ctx()).expect("args render")
    }

    // --- placeholders -------------------------------------------------------

    #[test]
    fn substitutes_every_placeholder() {
        let argv = render_ok_args(
            "{{prompt}}\n{{model}}\n{{base_url}}\n{{openai_base_url}}\n{{api_key}}\n\
             {{agent_key}}\n{{home}}\n{{workdir}}\n{{cache}}",
        );
        let expected: Vec<String> = [
            ctx().prompt.as_str(),
            "test-model-1",
            "https://tap.local:19000/agent/claude-code",
            "https://tap.local:19000/agent/claude-code/v1",
            "sk-test-key",
            "claude-code",
            "/sandboxes/r1/c1/sc/home",
            "/sandboxes/r1/c1/sc/work",
            "/cache/claude-code",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(argv, expected);
    }

    #[test]
    fn base_url_trailing_slash_is_stripped() {
        let mut c = ctx();
        c.base_url = "https://example.com/".into();
        assert_eq!(
            render_args("{{base_url}}", &c).unwrap(),
            vec!["https://example.com"]
        );
        c.base_url = "https://example.com//".into();
        assert_eq!(
            render_args("{{base_url}}", &c).unwrap(),
            vec!["https://example.com"]
        );
    }

    #[test]
    fn openai_base_url_gets_v1_appended() {
        assert_eq!(
            render_ok_args("{{openai_base_url}}"),
            vec!["https://tap.local:19000/agent/claude-code/v1"]
        );
    }

    #[test]
    fn openai_base_url_not_doubled_when_already_v1() {
        let mut c = ctx();
        c.base_url = "https://example.com/v1".into();
        assert_eq!(
            render_args("{{openai_base_url}}", &c).unwrap(),
            vec!["https://example.com/v1"]
        );
        // Trailing slash is stripped before the /v1 check.
        c.base_url = "https://example.com/v1/".into();
        assert_eq!(
            render_args("{{openai_base_url}}", &c).unwrap(),
            vec!["https://example.com/v1"]
        );
    }

    #[test]
    fn openai_base_url_empty_when_base_empty() {
        let mut c = ctx();
        c.base_url = String::new();
        // The env line referencing it is dropped, not rendered as bare `/v1`.
        let env = render_env("OPENAI_BASE_URL={{openai_base_url}}\nUNRELATED=1", &c).unwrap();
        assert_eq!(env, vec![("UNRELATED".to_string(), "1".to_string())]);
    }

    #[test]
    fn unknown_placeholder_is_an_error_in_args() {
        let err = render_args("--model {{nonsense}}", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unknown placeholder"), "{err}");
        // The message shows the placeholder as written in the template.
        assert!(err.to_string().contains("{{nonsense}}"), "{err}");
    }

    #[test]
    fn unknown_placeholder_is_an_error_in_env() {
        let err = render_env("KEY={{typo}}", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unknown placeholder"), "{err}");
    }

    #[test]
    fn unknown_placeholder_is_an_error_in_files() {
        let err = render_files("@@ ~/x\nvalue = {{typo}}", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unknown placeholder"), "{err}");
    }

    #[test]
    fn unknown_placeholder_is_an_error_in_file_header() {
        let err = render_files("@@ ~/{{typo}}/config.toml\nx", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unknown placeholder"), "{err}");
    }

    #[test]
    fn unclosed_placeholder_is_an_error() {
        let err = render_args("--model {{model", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unclosed"), "{err}");
    }

    // --- args splitting and quoting ----------------------------------------

    #[test]
    fn several_args_per_line_split_on_whitespace() {
        let argv = render_ok_args("--output-format stream-json\n--sandbox read-only");
        assert_eq!(
            argv,
            vec!["--output-format", "stream-json", "--sandbox", "read-only"]
        );
    }

    #[test]
    fn double_quotes_keep_whitespace_together() {
        let argv = render_ok_args("--flag \"two words\"");
        assert_eq!(argv, vec!["--flag", "two words"]);
    }

    #[test]
    fn single_quotes_keep_whitespace_together() {
        let argv = render_ok_args("--flag 'two words'");
        assert_eq!(argv, vec!["--flag", "two words"]);
    }

    #[test]
    fn adjacent_quoted_and_unquoted_concatenate() {
        // Shell-style: `a"b c"d` is one word.
        let argv = render_ok_args("a\"b c\"d");
        assert_eq!(argv, vec!["ab cd"]);
    }

    #[test]
    fn escaped_whitespace_does_not_split() {
        let argv = render_ok_args("a\\ b");
        assert_eq!(argv, vec!["a b"]);
    }

    #[test]
    fn escapes_inside_double_quotes() {
        // `\"` and `\\` escape; `\x` keeps a literal backslash (shell rules).
        let argv = render_ok_args("\"\\\"\" \"\\\\\" \"\\x\"");
        assert_eq!(argv, vec!["\"", "\\", "\\x"]);
    }

    #[test]
    fn single_quotes_are_fully_literal() {
        let argv = render_ok_args("'a\\nb'");
        assert_eq!(argv, vec!["a\\nb"]);
    }

    #[test]
    fn empty_quotes_produce_an_empty_argument() {
        let argv = render_ok_args("--flag \"\"");
        assert_eq!(argv, vec!["--flag", ""]);
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        let err = render_args("--flag \"never closed", &ctx()).unwrap_err();
        assert!(err.to_string().contains("unterminated quote"), "{err}");
    }

    #[test]
    fn dangling_backslash_is_an_error() {
        let err = render_args("--flag trailing\\", &ctx()).unwrap_err();
        assert!(err.to_string().contains("dangling backslash"), "{err}");
    }

    #[test]
    fn prompt_with_spaces_stays_one_argument() {
        // §6.4: split first, substitute after — spaces in the prompt do not
        // create extra arguments.
        let argv = render_ok_args("-p {{prompt}}");
        assert_eq!(argv.len(), 2);
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], ctx().prompt);
    }

    #[test]
    fn substituted_values_are_never_reparsed() {
        let mut c = ctx();
        c.prompt = "say \"hi\" --model injected {{model}}".into();
        let argv = render_args("-p {{prompt}}", &c).unwrap();
        assert_eq!(argv, vec!["-p", "say \"hi\" --model injected {{model}}"]);
    }

    #[test]
    fn placeholder_embedded_in_a_token() {
        // OpenCode-style `--model tokenswitch/{{model}}`.
        let argv = render_ok_args("--model tokenswitch/{{model}}");
        assert_eq!(argv, vec!["--model", "tokenswitch/test-model-1"]);
    }

    // --- line dropping and comments ----------------------------------------

    #[test]
    fn line_with_empty_placeholder_is_dropped() {
        let mut c = ctx();
        c.agent_key = String::new();
        let argv = render_args("--model {{model}}\n--agent {{agent_key}}\n--verbose", &c).unwrap();
        assert_eq!(argv, vec!["--model", "test-model-1", "--verbose"]);
    }

    #[test]
    fn dropping_removes_the_whole_line_not_one_token() {
        let mut c = ctx();
        c.agent_key = String::new();
        let argv = render_args("--prefix x {{agent_key}} y\nkeep", &c).unwrap();
        assert_eq!(argv, vec!["keep"]);
    }

    #[test]
    fn embedded_reference_to_empty_placeholder_drops_line() {
        let mut c = ctx();
        c.agent_key = String::new();
        let argv = render_args("--url={{base_url}}/agent/{{agent_key}}\nkeep", &c).unwrap();
        assert_eq!(argv, vec!["keep"]);
    }

    #[test]
    fn comment_lines_are_dropped_in_args() {
        let argv = render_ok_args("# a comment\n--verbose\n   # indented comment\n--json");
        assert_eq!(argv, vec!["--verbose", "--json"]);
    }

    #[test]
    fn blank_lines_are_dropped_in_args() {
        let argv = render_ok_args("--verbose\n\n   \n--json");
        assert_eq!(argv, vec!["--verbose", "--json"]);
    }

    #[test]
    fn hash_mid_line_is_not_a_comment() {
        // §6.4 only drops lines *starting* with `#`.
        let argv = render_ok_args("--x # y");
        assert_eq!(argv, vec!["--x", "#", "y"]);
    }

    // --- env ----------------------------------------------------------------

    #[test]
    fn env_parses_key_value_pairs() {
        let env = render_env("A=1\nB={{model}}", &ctx()).unwrap();
        assert_eq!(
            env,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "test-model-1".to_string()),
            ]
        );
    }

    #[test]
    fn env_value_may_contain_equals() {
        let env = render_env("KEY=a=b=c", &ctx()).unwrap();
        assert_eq!(env, vec![("KEY".to_string(), "a=b=c".to_string())]);
    }

    #[test]
    fn env_empty_value_is_kept() {
        // Line dropping applies to empty *placeholders*, not empty literals.
        let env = render_env("KEY=", &ctx()).unwrap();
        assert_eq!(env, vec![("KEY".to_string(), String::new())]);
    }

    #[test]
    fn env_line_with_empty_placeholder_is_dropped() {
        let mut c = ctx();
        c.api_key = String::new();
        let env = render_env("TOKEN={{api_key}}\nSTATIC=1", &c).unwrap();
        assert_eq!(env, vec![("STATIC".to_string(), "1".to_string())]);
    }

    #[test]
    fn env_comments_and_blanks_are_dropped() {
        let env = render_env("# comment\nA=1\n\n  # another\nB=2", &ctx()).unwrap();
        assert_eq!(
            env,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "2".to_string()),
            ]
        );
    }

    #[test]
    fn env_line_without_equals_is_an_error() {
        let err = render_env("NOT_A_PAIR", &ctx()).unwrap_err();
        assert!(err.to_string().contains("KEY=VALUE"), "{err}");
    }

    #[test]
    fn env_invalid_key_is_an_error() {
        for bad in ["1KEY=x", "MY-KEY=x", " KEY=x", "=x"] {
            assert!(
                render_env(bad, &ctx()).is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn env_values_are_verbatim_no_quote_processing() {
        // There is no shell: quotes are literal characters.
        let env = render_env("KEY=\"quoted\"", &ctx()).unwrap();
        assert_eq!(env, vec![("KEY".to_string(), "\"quoted\"".to_string())]);
    }

    // --- files --------------------------------------------------------------

    #[test]
    fn file_block_in_home() {
        let files = render_files("@@ ~/.codex/config.toml\nmodel = \"{{model}}\"", &ctx()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].base, FileBase::Home);
        assert_eq!(files[0].path, PathBuf::from(".codex/config.toml"));
        assert_eq!(files[0].content, "model = \"test-model-1\"");
        assert_eq!(files[0].display_path(), "~/.codex/config.toml");
    }

    #[test]
    fn file_block_in_workdir() {
        let files =
            render_files("@@ ./validator-secret.txt\nTSV-0123456789abcdef", &ctx()).unwrap();
        assert_eq!(files[0].base, FileBase::Workdir);
        assert_eq!(files[0].path, PathBuf::from("validator-secret.txt"));
        assert_eq!(files[0].display_path(), "./validator-secret.txt");
    }

    #[test]
    fn file_block_runs_to_the_next_header() {
        let template = "@@ ~/a.txt\nalpha\n@@ ./b.txt\nbeta";
        let files = render_files(template, &ctx()).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].content, "alpha");
        assert_eq!(files[1].content, "beta");
    }

    #[test]
    fn absolute_file_paths_are_rejected() {
        for bad in [
            "@@ /etc/passwd\nx",
            "@@ ~/x/../../etc/passwd\nx",
            "@@ ~/a/../b\nx",
        ] {
            assert!(
                render_files(bad, &ctx()).is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn dotdot_after_workdir_prefix_is_rejected() {
        let err = render_files("@@ ./../escape.txt\nx", &ctx()).unwrap_err();
        assert!(err.to_string().contains(".."), "{err}");
    }

    #[test]
    fn bare_or_malformed_prefixes_are_rejected() {
        for bad in ["@@ ~\nx", "@@ ~root/x\nx", "@@ x/y\nx", "@@\nx"] {
            assert!(
                render_files(bad, &ctx()).is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn file_content_never_drops_lines() {
        // §6.4: file content substitutes placeholders but does not drop lines,
        // even when a referenced placeholder is empty.
        let mut c = ctx();
        c.agent_key = String::new();
        let files = render_files("@@ ~/x.txt\nkey = \"{{agent_key}}\"\nstatic", &c).unwrap();
        assert_eq!(files[0].content, "key = \"\"\nstatic");
    }

    #[test]
    fn file_content_preserves_blank_hash_and_indented_lines() {
        let template = "@@ ~/x.txt\nfirst\n\n# not a comment here\n  indented  ";
        let files = render_files(template, &ctx()).unwrap();
        assert_eq!(
            files[0].content,
            "first\n\n# not a comment here\n  indented  "
        );
    }

    #[test]
    fn empty_file_content_is_allowed() {
        let files = render_files("@@ ~/empty.txt\n@@ ~/other.txt\nx", &ctx()).unwrap();
        assert_eq!(files[0].content, "");
        assert_eq!(files[1].content, "x");
    }

    #[test]
    fn content_before_first_header_is_an_error() {
        let err = render_files("stray content\n@@ ~/x.txt\nx", &ctx()).unwrap_err();
        assert!(err.to_string().contains("outside a file block"), "{err}");
    }

    #[test]
    fn comments_and_blanks_before_first_header_are_fine() {
        let files = render_files("# files for this agent\n\n@@ ~/x.txt\nx", &ctx()).unwrap();
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn empty_files_template_yields_no_files() {
        assert_eq!(render_files("", &ctx()).unwrap(), vec![]);
    }

    // --- continue template / aggregation / validation -----------------------

    #[test]
    fn empty_continue_template_means_no_multi_turn() {
        for empty in ["", "\n\n", "# only a comment\n"] {
            let templates = CommandTemplates {
                args: "-p {{prompt}}".into(),
                continue_args: empty.into(),
                env: String::new(),
                files: String::new(),
            };
            let rendered = templates.render(&ctx()).unwrap();
            assert_eq!(rendered.continue_argv, None, "template `{empty}`");
        }
    }

    #[test]
    fn continue_template_is_a_complete_argv_not_an_append() {
        let templates = CommandTemplates {
            args: "-p {{prompt}}".into(),
            continue_args: "--continue\n-p {{prompt}}\n--verbose".into(),
            env: String::new(),
            files: String::new(),
        };
        let rendered = templates.render(&ctx()).unwrap();
        assert_eq!(rendered.argv, vec!["-p".to_string(), ctx().prompt]);
        assert_eq!(
            rendered.continue_argv,
            Some(vec![
                "--continue".to_string(),
                "-p".to_string(),
                ctx().prompt,
                "--verbose".to_string(),
            ])
        );
    }

    #[test]
    fn template_has_content_reflects_effective_lines() {
        assert!(!template_has_content(""));
        assert!(!template_has_content("  \n# c\n"));
        assert!(template_has_content("-p"));
    }

    #[test]
    fn validate_accepts_well_formed_templates() {
        let templates = CommandTemplates {
            args: "-p {{prompt}}\n--model {{model}}".into(),
            continue_args: "--continue\n-p {{prompt}}".into(),
            env: "KEY={{api_key}}".into(),
            files: "@@ ~/.x/config.toml\nmodel = \"{{model}}\"".into(),
        };
        templates.validate().unwrap();
    }

    #[test]
    fn validate_rejects_unknown_placeholders_and_bad_paths() {
        let bad_placeholder = CommandTemplates {
            args: "{{uh_oh}}".into(),
            ..CommandTemplates::default()
        };
        assert!(bad_placeholder.validate().is_err());
        let bad_path = CommandTemplates {
            files: "@@ ~/a/../../b\nx".into(),
            ..CommandTemplates::default()
        };
        assert!(bad_path.validate().is_err());
    }

    // --- end-to-end with the appendix B presets -----------------------------

    #[test]
    fn claude_preset_end_to_end() {
        let templates = CommandTemplates {
            args: "-p {{prompt}}\n--output-format stream-json\n--verbose\n--model {{model}}\n--allowedTools Read\n--max-turns 6\n".into(),
            continue_args: "--continue\n-p {{prompt}}\n--output-format stream-json\n--verbose\n--model {{model}}\n--allowedTools Read\n--max-turns 6\n".into(),
            env: "ANTHROPIC_BASE_URL={{base_url}}\nANTHROPIC_AUTH_TOKEN={{api_key}}\nANTHROPIC_MODEL={{model}}\nDISABLE_AUTOUPDATER=1\n".into(),
            files: String::new(),
        };
        templates.validate().unwrap();
        let rendered = templates.render(&ctx()).unwrap();
        assert_eq!(
            rendered.argv,
            vec![
                "-p",
                ctx().prompt.as_str(),
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "test-model-1",
                "--allowedTools",
                "Read",
                "--max-turns",
                "6",
            ]
        );
        assert_eq!(
            rendered.env,
            vec![
                ("ANTHROPIC_BASE_URL".to_string(), ctx().base_url.clone()),
                (
                    "ANTHROPIC_AUTH_TOKEN".to_string(),
                    "sk-test-key".to_string()
                ),
                ("ANTHROPIC_MODEL".to_string(), "test-model-1".to_string()),
                ("DISABLE_AUTOUPDATER".to_string(), "1".to_string()),
            ]
        );
        assert!(rendered.files.is_empty());
    }

    #[test]
    fn codex_files_preset_end_to_end() {
        let files_template = "@@ ~/.codex/config.toml\n\
             model_provider = \"tokenswitch\"\n\
             model = \"{{model}}\"\n\
             \n\
             [model_providers.tokenswitch]\n\
             name = \"TokenSwitch\"\n\
             base_url = \"{{openai_base_url}}\"\n\
             env_key = \"TOKENSWITCH_API_KEY\"\n\
             wire_api = \"responses\"\n";
        let files = render_files(files_template, &ctx()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].base, FileBase::Home);
        assert_eq!(files[0].path, PathBuf::from(".codex/config.toml"));
        assert_eq!(
            files[0].content,
            "model_provider = \"tokenswitch\"\n\
             model = \"test-model-1\"\n\
             \n\
             [model_providers.tokenswitch]\n\
             name = \"TokenSwitch\"\n\
             base_url = \"https://tap.local:19000/agent/claude-code/v1\"\n\
             env_key = \"TOKENSWITCH_API_KEY\"\n\
             wire_api = \"responses\""
        );
    }

    #[test]
    fn codex_env_uses_sandbox_home() {
        let env = render_env(
            "CODEX_HOME={{home}}/.codex\nTOKENSWITCH_API_KEY={{api_key}}",
            &ctx(),
        )
        .unwrap();
        assert_eq!(
            env,
            vec![
                (
                    "CODEX_HOME".to_string(),
                    "/sandboxes/r1/c1/sc/home/.codex".to_string()
                ),
                ("TOKENSWITCH_API_KEY".to_string(), "sk-test-key".to_string()),
            ]
        );
    }

    #[test]
    fn empty_args_template_yields_empty_argv() {
        assert_eq!(render_ok_args(""), Vec::<String>::new());
    }
}
