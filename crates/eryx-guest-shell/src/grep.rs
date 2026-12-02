//! `grep`: print lines matching a pattern, ported from conch-shell and
//! included under eryx's licence (MIT OR Apache-2.0) by its author.
//!
//! ```text
//! grep [-vinclLHhqsEFwxorR] [-m NUM] [-A NUM] [-B NUM] [-C NUM] [-NUM]
//!      [-e PATTERN]... [PATTERN] [FILE]...
//! ```
//!
//! Patterns are GNU basic regular expressions by default, as in grep: `\|`,
//! `\+`, `\?`, `\(..\)` and `\{n,m\}` are operators, and plain `| + ? ( ) { }`
//! are literal. `-E` takes extended (regex-lite) syntax instead, and `-F` takes
//! patterns literally. Lines are matched even if they aren't valid UTF-8 and
//! are printed as they are. With no file, or `-`, it reads stdin. Exit
//! status: 0 if a line matched, 1 if none did, 2 on an error (unless `-q`
//! already found a match).
//!
//! As in GNU grep: `-r` searches directories recursively (the working
//! directory with no file), following symlinks only when they're operands,
//! and `-R` follows all of them; names show for files found in a directory
//! and with several operands. `-A`, `-B` and `-C` print context lines
//! (`name-NUM-line`), with `--` between groups that aren't adjacent, and
//! `-o` prints each match on its own line. Files are searched in name order.

use std::io::Write as _;

use brush_core::{ExecutionContext, ExecutionResult, ShellExtensions, builtins, error};

use crate::input::{read_file, read_stdin};

pub struct GrepCommand {
    args: Vec<String>,
}

impl builtins::ParseArgs for GrepCommand {
    fn content(
        _name: &str,
        content_type: builtins::ContentType,
        _options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        match content_type {
            builtins::ContentType::ManPage => error::unimp("no man page"),
            builtins::ContentType::ShortUsage => Ok(
                "grep [-vinclLHhqsEFwxorR] [-m NUM] [-A NUM] [-B NUM] [-C NUM] \
                    [-e PATTERN]... [PATTERN] [FILE]..."
                    .into(),
            ),
            _ => Ok("grep - print lines that match patterns".into()),
        }
    }

    fn parse(invocation: builtins::Invocation<'_>) -> Result<Self, builtins::UsageError> {
        let args = invocation
            .into_args()
            .iter()
            .map(ToString::to_string)
            .collect();
        Ok(Self { args })
    }
}

/// `grep` in an execution whose allowed commands leave it out: it fails as
/// an uninstalled command would. A stub rather than a disabled builtin, which
/// is state a script could change back (bash's `enable`).
pub struct GrepRefused;

impl builtins::ParseArgs for GrepRefused {
    fn content(
        name: &str,
        content_type: builtins::ContentType,
        options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        GrepCommand::content(name, content_type, options)
    }

    fn parse(_invocation: builtins::Invocation<'_>) -> Result<Self, builtins::UsageError> {
        Ok(Self)
    }
}

impl<SE: ShellExtensions> builtins::Builtin<SE> for GrepRefused {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // As the shell reports a command it can't find.
        writeln!(context.stderr(), "error: command not found: grep")?;
        Ok(ExecutionResult::new(127))
    }
}

impl<SE: ShellExtensions> builtins::Builtin<SE> for GrepCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        let opts = match Opts::parse(&self.args) {
            Ok(o) => o,
            Err(e) => {
                writeln!(context.stderr(), "grep: {e}")?;
                return Ok(ExecutionResult::new(2));
            }
        };
        let regex = match opts.regex() {
            Ok(r) => r,
            Err(e) => {
                writeln!(context.stderr(), "grep: {e}")?;
                return Ok(ExecutionResult::new(2));
            }
        };

        let resolve = |path: &str| context.shell.absolute_path(path);
        let mut errors = Vec::new();
        let files = inputs(&opts, &resolve, &mut errors);
        let mut failed = !errors.is_empty();
        if !opts.no_messages {
            for e in errors {
                writeln!(context.stderr(), "grep: {e}")?;
            }
        }
        let mut matched = false;
        let mut out = context.stdout();
        // Whether anything was printed yet, for the `--` between groups.
        let mut printed = false;
        for (file, in_directory) in &files {
            let show_name = opts
                .with_filename
                .unwrap_or(*in_directory || opts.files.len() > 1);
            // An operand `-` is stdin; a file of that name found in a
            // directory isn't.
            let stdin = file == "-" && !in_directory;
            let data = if stdin {
                read_stdin(&context).await
            } else {
                read_file(&context, file)
            };
            let data = match data {
                Ok(d) => d,
                Err(e) => {
                    failed = true;
                    if !opts.no_messages {
                        writeln!(context.stderr(), "grep: {file}: {e}")?;
                    }
                    continue;
                }
            };
            let name = if stdin { "(standard input)" } else { file };
            matched |= search(
                &data,
                &regex,
                &opts,
                show_name.then_some(name),
                &mut out,
                &mut printed,
            )?;
            if matched && opts.quiet {
                break;
            }
        }
        out.flush()?;
        let code = match (matched, failed) {
            (true, _) if opts.quiet => 0,
            (_, true) => 2,
            (true, false) => 0,
            (false, false) => 1,
        };
        Ok(ExecutionResult::new(code))
    }
}

/// Search one input, printing what the options ask for; whether a line
/// matched. `printed` says whether any line was printed yet, by this input
/// or one before it, so a group of context lines can be set apart.
fn search(
    data: &[u8],
    regex: &regex_lite::Regex,
    opts: &Opts,
    name: Option<&str>,
    out: &mut impl std::io::Write,
    printed: &mut bool,
) -> std::io::Result<bool> {
    let print_lines =
        !(opts.quiet || opts.files_with_matches || opts.files_without_match || opts.count);
    let (before, after) = opts.context();
    let separator = opts
        .group_separator
        .as_deref()
        .filter(|_| opts.has_context());
    let prefix = |out: &mut dyn std::io::Write, number: usize, mark: char| {
        if let Some(name) = name {
            write!(out, "{name}{mark}")?;
        }
        if opts.line_number {
            write!(out, "{number}{mark}")?;
        }
        Ok::<_, std::io::Error>(())
    };
    let lines: Vec<&[u8]> = lines(data).collect();
    let mut count = 0usize;
    // The last line printed (context included), and how many lines of
    // context after a match are still to print.
    let (mut last, mut after_left) = (None::<usize>, 0usize);
    for (i, line) in lines.iter().enumerate() {
        let done = opts.max_count.is_some_and(|max| count >= max);
        let text = String::from_utf8_lossy(line);
        let selected = !done && regex.is_match(&text) != opts.invert;
        if !selected {
            // Context, `-o` suppressing it, but counting it as printed.
            if print_lines && after_left > 0 {
                after_left -= 1;
                if !opts.only_matching {
                    prefix(out, i + 1, '-')?;
                    out.write_all(line)?;
                    out.write_all(b"\n")?;
                }
                last = Some(i);
            } else if done {
                break;
            }
            continue;
        }
        count += 1;
        if !print_lines {
            if opts.quiet || opts.files_with_matches || opts.files_without_match {
                break;
            }
            continue;
        }
        let first = last.map_or(0, |l| l + 1).max(i.saturating_sub(before));
        if let Some(separator) = separator
            && *printed
            && last.is_none_or(|l| first > l + 1)
        {
            writeln!(out, "{separator}")?;
        }
        for (j, context) in lines.iter().enumerate().take(i).skip(first) {
            if !opts.only_matching {
                prefix(out, j + 1, '-')?;
                out.write_all(context)?;
                out.write_all(b"\n")?;
            }
        }
        if opts.only_matching {
            // Nothing for an inverted match; empty matches print nothing.
            if !opts.invert {
                for m in regex.find_iter(&text).filter(|m| !m.is_empty()) {
                    prefix(out, i + 1, ':')?;
                    writeln!(out, "{}", m.as_str())?;
                }
            }
        } else {
            prefix(out, i + 1, ':')?;
            // The line as it was, invalid UTF-8 included.
            out.write_all(line)?;
            out.write_all(b"\n")?;
        }
        *printed = true;
        last = Some(i);
        after_left = after;
    }
    if opts.quiet {
        return Ok(count > 0);
    }
    match name {
        _ if opts.files_with_matches && count > 0 => writeln!(out, "{}", name_or_stdin(name))?,
        _ if opts.files_without_match && count == 0 => writeln!(out, "{}", name_or_stdin(name))?,
        Some(name) if opts.count => writeln!(out, "{name}:{count}")?,
        None if opts.count => writeln!(out, "{count}")?,
        _ => {}
    }
    Ok(count > 0)
}

/// Deepest a `-R` search goes, which may follow a symlink loop.
// ponytail: a depth cap rather than loop detection, which WASI's metadata
// (no inode numbers) makes awkward; GNU reports the loop instead.
const MAX_DEPTH: usize = 128;

/// The files to search, each with whether it was found in a directory (so
/// its name shows), resolving paths with `resolve`; problems go to `errors`.
fn inputs(
    opts: &Opts,
    resolve: &dyn Fn(&str) -> std::path::PathBuf,
    errors: &mut Vec<String>,
) -> Vec<(String, bool)> {
    let mut files = Vec::new();
    if opts.files.is_empty() {
        if opts.recursive {
            walk("", ".", opts.dereference, 0, resolve, &mut files, errors);
        } else {
            files.push(("-".to_owned(), false));
        }
    }
    for file in &opts.files {
        // An operand is followed, a symlink included.
        if opts.recursive
            && file != "-"
            && std::fs::metadata(resolve(file)).is_ok_and(|m| m.is_dir())
        {
            walk(file, file, opts.dereference, 0, resolve, &mut files, errors);
        } else {
            files.push((file.clone(), false));
        }
    }
    files
}

/// Add the files under `dir` (read as `path`) to `files`, named under
/// `dir`, in name order: symlinks only with `follow`, and only regular files.
fn walk(
    dir: &str,
    path: &str,
    follow: bool,
    depth: usize,
    resolve: &dyn Fn(&str) -> std::path::PathBuf,
    files: &mut Vec<(String, bool)>,
    errors: &mut Vec<String>,
) {
    let shown = if dir.is_empty() { "." } else { dir };
    if depth > MAX_DEPTH {
        errors.push(format!("{shown}: directories nested too deeply"));
        return;
    }
    let mut names: Vec<String> = match std::fs::read_dir(resolve(path)) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) => return errors.push(format!("{shown}: {e}")),
    };
    names.sort();
    for name in names {
        let join = |base: &str| match base {
            "" => name.clone(),
            b if b.ends_with('/') => format!("{b}{name}"),
            b => format!("{b}/{name}"),
        };
        let (child, child_path) = (join(dir), join(path));
        let meta = match std::fs::symlink_metadata(resolve(&child_path)) {
            Ok(m) if m.file_type().is_symlink() && !follow => continue,
            Ok(m) if m.file_type().is_symlink() => std::fs::metadata(resolve(&child_path)),
            other => other,
        };
        match meta {
            Ok(m) if m.is_dir() => walk(
                &child,
                &child_path,
                follow,
                depth + 1,
                resolve,
                files,
                errors,
            ),
            Ok(m) if m.is_file() => files.push((child, true)),
            Ok(_) => {}
            Err(e) => errors.push(format!("{child}: {e}")),
        }
    }
}

/// The lines of `data`, without their `\n`. Bytes that aren't UTF-8 stay in
/// their line rather than dropping it.
fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let body = data.strip_suffix(b"\n").unwrap_or(data);
    (!data.is_empty())
        .then(|| body.split(|&b| b == b'\n'))
        .into_iter()
        .flatten()
}

fn name_or_stdin(name: Option<&str>) -> &str {
    name.unwrap_or("(standard input)")
}

#[derive(Debug, Default)]
struct Opts {
    patterns: Vec<String>,
    files: Vec<String>,
    invert: bool,
    ignore_case: bool,
    line_number: bool,
    count: bool,
    files_with_matches: bool,
    files_without_match: bool,
    /// `-H` (true) or `-h` (false); otherwise names show for several files.
    with_filename: Option<bool>,
    quiet: bool,
    no_messages: bool,
    fixed: bool,
    /// `-E`: the patterns are already ERE; otherwise they're GNU BRE.
    extended: bool,
    word: bool,
    line: bool,
    max_count: Option<usize>,
    /// `-r`, and `-R` (which also sets `dereference`).
    recursive: bool,
    dereference: bool,
    /// `-o`.
    only_matching: bool,
    /// `-A`, `-B` and `-C` (or `-NUM`): `-A` and `-B` win over `-C`.
    after: Option<usize>,
    before: Option<usize>,
    context: Option<usize>,
    /// Printed between context groups: `--`, or `--group-separator`'s;
    /// `None` with `--no-group-separator`.
    group_separator: Option<String>,
}

impl Opts {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut opts = Self {
            group_separator: Some("--".to_owned()),
            ..Self::default()
        };
        let mut positional = Vec::new();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--" {
                positional.extend(it.by_ref().cloned());
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (name, value) = match long.split_once('=') {
                    Some((n, v)) => (n, Some(v.to_owned())),
                    None => (long, None),
                };
                let mut value = || {
                    value
                        .clone()
                        .or_else(|| it.next().cloned())
                        .ok_or_else(|| format!("option '--{name}' requires an argument"))
                };
                match name {
                    "invert-match" => opts.invert = true,
                    "ignore-case" => opts.ignore_case = true,
                    "line-number" => opts.line_number = true,
                    "count" => opts.count = true,
                    "files-with-matches" => opts.files_with_matches = true,
                    "files-without-match" => opts.files_without_match = true,
                    "with-filename" => opts.with_filename = Some(true),
                    "no-filename" => opts.with_filename = Some(false),
                    "quiet" | "silent" => opts.quiet = true,
                    "no-messages" => opts.no_messages = true,
                    "extended-regexp" => opts.extended = true,
                    "fixed-strings" => opts.fixed = true,
                    "word-regexp" => opts.word = true,
                    "line-regexp" => opts.line = true,
                    "regexp" => opts.patterns.push(value()?),
                    "max-count" => opts.max_count = Some(parse_count(&value()?)?),
                    "recursive" => opts.recursive = true,
                    "dereference-recursive" => (opts.recursive, opts.dereference) = (true, true),
                    "only-matching" => opts.only_matching = true,
                    "after-context" => opts.after = Some(parse_context(&value()?)?),
                    "before-context" => opts.before = Some(parse_context(&value()?)?),
                    "context" => opts.context = Some(parse_context(&value()?)?),
                    "group-separator" => opts.group_separator = Some(value()?),
                    "no-group-separator" => opts.group_separator = None,
                    _ => return Err(format!("unrecognized option '--{name}'")),
                }
                continue;
            }
            let Some(shorts) = arg.strip_prefix('-').filter(|s| !s.is_empty()) else {
                positional.push(arg.clone());
                continue;
            };
            // `-NUM` is `-C NUM`, its digits possibly among other options.
            let mut digits = String::new();
            for (i, c) in shorts.char_indices() {
                if c.is_ascii_digit() {
                    digits.push(c);
                    continue;
                }
                if !digits.is_empty() {
                    opts.context = Some(parse_context(&std::mem::take(&mut digits))?);
                }
                // `-e` and `-m` take the rest of this argument, or the next one.
                let mut value = || {
                    let rest = &shorts[i + c.len_utf8()..];
                    if rest.is_empty() {
                        it.next()
                            .cloned()
                            .ok_or_else(|| format!("option requires an argument -- '{c}'"))
                    } else {
                        Ok(rest.to_owned())
                    }
                };
                match c {
                    'v' => opts.invert = true,
                    'i' => opts.ignore_case = true,
                    'n' => opts.line_number = true,
                    'c' => opts.count = true,
                    'l' => opts.files_with_matches = true,
                    'L' => opts.files_without_match = true,
                    'H' => opts.with_filename = Some(true),
                    'h' => opts.with_filename = Some(false),
                    'q' => opts.quiet = true,
                    's' => opts.no_messages = true,
                    'E' => opts.extended = true,
                    'F' => opts.fixed = true,
                    'w' => opts.word = true,
                    'x' => opts.line = true,
                    'e' => {
                        opts.patterns.push(value()?);
                        break;
                    }
                    'm' => {
                        opts.max_count = Some(parse_count(&value()?)?);
                        break;
                    }
                    'r' => opts.recursive = true,
                    'R' => (opts.recursive, opts.dereference) = (true, true),
                    'o' => opts.only_matching = true,
                    'A' | 'B' | 'C' => {
                        let n = Some(parse_context(&value()?)?);
                        match c {
                            'A' => opts.after = n,
                            'B' => opts.before = n,
                            _ => opts.context = n,
                        }
                        break;
                    }
                    _ => return Err(format!("invalid option -- '{c}'")),
                }
            }
            if !digits.is_empty() {
                opts.context = Some(parse_context(&digits)?);
            }
        }
        if opts.patterns.is_empty() {
            if positional.is_empty() {
                return Err("usage: grep [OPTION]... PATTERN [FILE]...".into());
            }
            opts.patterns.push(positional.remove(0));
        }
        opts.files = positional;
        Ok(opts)
    }

    /// Lines of context before and after each match.
    fn context(&self) -> (usize, usize) {
        let context = self.context.unwrap_or(0);
        (
            self.before.unwrap_or(context),
            self.after.unwrap_or(context),
        )
    }

    /// Whether any context was asked for, `0` included: then groups that
    /// aren't adjacent are separated.
    fn has_context(&self) -> bool {
        self.after.is_some() || self.before.is_some() || self.context.is_some()
    }

    /// One regex for all patterns, with the options applied.
    fn regex(&self) -> Result<regex_lite::Regex, regex_lite::Error> {
        let mut patterns: Vec<&str> = self
            .patterns
            .iter()
            // A newline separates patterns, as in GNU grep.
            .flat_map(|p| p.split('\n'))
            .collect();
        // regex-lite takes the first alternative that matches where GNU
        // takes the longest, which `-o` shows: longest first, so several
        // patterns (`-e a -e ab`) match as GNU's do.
        // ponytail: alternation inside one -E pattern (`a|ab`) still takes
        // the first; needs a leftmost-longest engine.
        patterns.sort_by_key(|p| std::cmp::Reverse(p.len()));
        let alternatives: Vec<String> = patterns
            .into_iter()
            .map(|p| {
                if self.fixed {
                    regex_lite::escape(p)
                } else if self.extended {
                    p.to_owned()
                } else {
                    bre_to_ere(p)
                }
            })
            .map(|p| format!("(?:{p})"))
            .collect();
        let mut pattern = alternatives.join("|");
        if self.word {
            pattern = format!(r"\b(?:{pattern})\b");
        }
        if self.line {
            pattern = format!("^(?:{pattern})$");
        }
        regex_lite::RegexBuilder::new(&pattern)
            .case_insensitive(self.ignore_case)
            .build()
    }
}

/// Translate a GNU basic regular expression (grep's default) to the extended
/// syntax regex-lite reads: `\|`, `\+`, `\?`, `\(`, `\)`, `\{` and `\}`
/// are operators, while plain `| + ? ( ) { }` are literal. A leading `*` is
/// literal too. Bracket expressions are copied as they are.
fn bre_to_ere(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    let mut at_start = true;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(op @ ('|' | '+' | '?' | '(' | ')' | '{' | '}')) => out.push(op),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push_str("\\\\"),
            },
            '|' | '+' | '?' | '(' | ')' | '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            '*' if at_start => out.push_str("\\*"),
            '[' => {
                // `[`, an optional `^`, then `]` as the first member is literal.
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.push(chars.next().unwrap_or('^'));
                }
                if chars.peek() == Some(&']') {
                    out.push_str("\\]");
                    chars.next();
                }
                for c in chars.by_ref() {
                    if c == '\\' {
                        // A backslash is literal inside a bracket expression.
                        out.push_str("\\\\");
                        continue;
                    }
                    out.push(c);
                    if c == ']' {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
        at_start = c == '^' && out.len() == 1;
    }
    out
}

fn parse_context(text: &str) -> Result<usize, String> {
    text.parse()
        .map_err(|_| format!("{text}: invalid context length argument"))
}

fn parse_count(text: &str) -> Result<usize, String> {
    text.parse()
        .map_err(|_| format!("invalid max count '{text}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(args: &[&str]) -> Opts {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        Opts::parse(&args).unwrap()
    }

    #[test]
    fn parses_bundled_short_options_and_values() {
        let o = opts(&["-inm2", "-efoo", "-e", "bar", "a.txt", "b.txt"]);
        assert!(o.ignore_case && o.line_number);
        assert_eq!(o.max_count, Some(2));
        assert_eq!(o.patterns, ["foo", "bar"]);
        assert_eq!(o.files, ["a.txt", "b.txt"]);

        let o = opts(&["--max-count=1", "--", "-v", "f"]);
        assert_eq!(o.patterns, ["-v"]);
        assert_eq!(o.files, ["f"]);
        assert!(Opts::parse(&["-Z".to_owned(), "x".to_owned()]).is_err());
        assert!(Opts::parse(&[]).is_err());
    }

    #[test]
    fn lines_keep_invalid_utf8_and_drop_the_final_newline() {
        let data = b"good\nba\xffd\nlast\n";
        let got: Vec<&[u8]> = lines(data).collect();
        assert_eq!(got, [&b"good"[..], b"ba\xffd", b"last"]);
        assert_eq!(lines(b"").count(), 0);
        assert_eq!(lines(b"\n").collect::<Vec<_>>(), [&b""[..]]);
        assert_eq!(lines(b"a").count(), 1);
        // A line with invalid UTF-8 still matches on its valid parts.
        let re = opts(&["d"]).regex().unwrap();
        let hits: Vec<_> = lines(data)
            .filter(|l| re.is_match(&String::from_utf8_lossy(l)))
            .collect();
        assert_eq!(hits, [&b"good"[..], b"ba\xffd"]);
    }

    #[test]
    fn basic_regexps_are_translated_unless_extended() {
        let m = |args: &[&str], line: &str| opts(args).regex().unwrap().is_match(line);
        // BRE (the default): escaped operators, literal plain ones.
        assert!(m(&["a\\|b"], "b"));
        assert!(m(&["ab\\+c"], "abbc"));
        assert!(m(&["^\\(ab\\)\\{2\\}$"], "abab"));
        assert!(m(&["a|b"], "a|b"));
        assert!(!m(&["a|b"], "a"));
        assert!(m(&["(x)"], "(x)"));
        assert!(m(&["a+"], "a+"));
        assert!(m(&["*x"], "*x"));
        assert!(m(&["[|+]"], "+"));
        assert!(m(&["[]a]"], "]"));
        assert!(m(&["a\\.b"], "a.b") && !m(&["a\\.b"], "axb"));
        // ERE with -E: as written.
        assert!(m(&["-E", "a|b"], "b"));
        assert!(m(&["-E", "ab+c"], "abbc"));
        assert!(m(&["-E", "a\\|b"], "a|b") && !m(&["-E", "a\\|b"], "b"));
    }

    /// What grep prints for `args` over `inputs` (`(name, data)`, a `None`
    /// name for stdin), and whether a line matched.
    fn grep(args: &[&str], inputs: &[(Option<&str>, &str)]) -> String {
        let o = opts(args);
        let re = o.regex().unwrap();
        let (mut out, mut printed) = (Vec::new(), false);
        for (name, data) in inputs {
            search(data.as_bytes(), &re, &o, *name, &mut out, &mut printed).unwrap();
        }
        String::from_utf8(out).unwrap()
    }

    /// Context lines and group separators, as GNU grep 3.12 prints them.
    #[test]
    fn context_matches_gnu() {
        let f = "a\nb\nmatch1\nc\nd\ne\nf\nmatch2\ng\n";
        assert_eq!(
            grep(
                &["-n", "-C1", "match"],
                &[(Some("d/f"), f), (Some("d/sub/g"), "x match y\n")]
            ),
            "d/f-2-b\nd/f:3:match1\nd/f-4-c\n--\nd/f-7-f\nd/f:8:match2\nd/f-9-g\n--\n\
             d/sub/g:1:x match y\n"
        );
        assert_eq!(
            grep(&["-2", "match1"], &[(None, f)]),
            "a\nb\nmatch1\nc\nd\n"
        );
        assert_eq!(
            grep(&["-12", "m"], &[(None, "1\n2\n3\nm\n")]),
            "1\n2\n3\nm\n"
        );
        // Overlapping context prints each line once.
        assert_eq!(
            grep(&["-B5", "match2"], &[(None, f)]),
            "match1\nc\nd\ne\nf\nmatch2\n"
        );
        // -A and -B win over -C, whatever the order; -A0 still separates.
        assert_eq!(
            grep(&["-A0", "-C1", "m"], &[(None, "1\n2\nm\n4\n5\n")]),
            "2\nm\n"
        );
        assert_eq!(grep(&["-A0", "m"], &[(None, "m\nz\nm\n")]), "m\n--\nm\n");
        assert_eq!(grep(&["-A1", "m"], &[(None, "m\nx\nm\n")]), "m\nx\nm\n");
        assert_eq!(
            grep(
                &["--group-separator=XX", "-A0", "m"],
                &[(None, "m\nz\nz\nm\n")]
            ),
            "m\nXX\nm\n"
        );
        assert_eq!(
            grep(
                &["--no-group-separator", "-A0", "m"],
                &[(None, "m\nz\nz\nm\n")]
            ),
            "m\nm\n"
        );
        // Across files, and for stdin named with -H.
        assert_eq!(
            grep(&["-A1", "m"], &[(Some("a"), "m\nz\n"), (Some("b"), "m\n")]),
            "a:m\na-z\n--\nb:m\n"
        );
        assert_eq!(
            grep(&["-nB1", "m"], &[(Some("(standard input)"), "1\nm\n")]),
            "(standard input)-1-1\n(standard input):2:m\n"
        );
        // After -m's last match, trailing context is printed, matches too.
        assert_eq!(
            grep(&["-n", "-m1", "-A2", "m"], &[(None, "m\nm\nz\nq\n")]),
            "1:m\n2-m\n3-z\n"
        );
        // Inverted, the non-matching lines are the context.
        assert_eq!(
            grep(&["-n", "-v", "-A1", "z"], &[(None, "m\nz\nm\n")]),
            "1:m\n2-z\n3:m\n"
        );
        // Counts ignore context.
        assert_eq!(grep(&["-c", "-C1", "match"], &[(None, f)]), "2\n");
    }

    /// `-o`, as GNU grep 3.12 prints it.
    #[test]
    fn only_matching_matches_gnu() {
        assert_eq!(grep(&["-on", "m"], &[(None, "xmx m\n")]), "1:m\n1:m\n");
        assert_eq!(
            grep(
                &["-on", "mat[a-z]*"],
                &[
                    (Some("d/f"), "a\nmatch1\n"),
                    (Some("d/sub/g"), "x match y\n")
                ]
            ),
            "d/f:2:match\nd/sub/g:1:match\n"
        );
        assert_eq!(grep(&["-o", "x*"], &[(None, "ab\n")]), "");
        assert_eq!(grep(&["-ov", "m"], &[(None, "a\nm\n")]), "");
        assert_eq!(grep(&["-co", "m"], &[(None, "m m\n")]), "1\n");
        // The longest of several patterns, as GNU's leftmost-longest.
        assert_eq!(
            grep(&["-Fo", "-e", "a", "-e", "ab"], &[(None, "ab\n")]),
            "ab\n"
        );
        assert_eq!(
            grep(&["-o", "-e", "a", "-e", "a.c"], &[(None, "abc\n")]),
            "abc\n"
        );
        // Context isn't printed, but counts as printed for the separators.
        assert_eq!(grep(&["-o", "-A1", "m"], &[(None, "m\nz\nm\n")]), "m\nm\n");
        assert_eq!(
            grep(&["-o", "-A1", "m"], &[(None, "m\nz\nz\nm\n")]),
            "m\n--\nm\n"
        );
        assert_eq!(
            grep(&["-on", "-C1", "m"], &[(None, "m\nz\nz\nm\n")]),
            "1:m\n4:m\n"
        );
    }

    /// `-r` and `-R` list files as GNU grep 3.12 does (sorted here): names
    /// under each directory operand, relative ones with none, symlinks
    /// followed as operands and, inside a directory, only with `-R`.
    #[test]
    fn recursive_inputs_match_gnu() {
        let root = std::env::temp_dir().join(format!("eryx-grep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("d/sub")).unwrap();
        std::fs::write(root.join("d/f"), "x\n").unwrap();
        std::fs::write(root.join("d/sub/g"), "x\n").unwrap();
        std::os::unix::fs::symlink("../f", root.join("d/sub/link")).unwrap();
        std::os::unix::fs::symlink("d", root.join("dl")).unwrap();
        let resolve = |path: &str| root.join(path);
        let list = |args: &[&str]| {
            let mut errors = Vec::new();
            let files = inputs(&opts(args), &resolve, &mut errors);
            (files, errors)
        };
        let named = |names: &[&str], shown: bool| -> Vec<(String, bool)> {
            names.iter().map(|n| ((*n).to_owned(), shown)).collect()
        };
        assert_eq!(list(&["-r", "x", "d"]).0, named(&["d/f", "d/sub/g"], true));
        assert_eq!(list(&["-r", "x", "d/"]).0, named(&["d/f", "d/sub/g"], true));
        assert_eq!(
            list(&["-R", "x", "d"]).0,
            named(&["d/f", "d/sub/g", "d/sub/link"], true)
        );
        assert_eq!(
            list(&["-r", "x", "dl"]).0,
            named(&["dl/f", "dl/sub/g"], true)
        );
        assert_eq!(list(&["-r", "x", "d/f"]).0, named(&["d/f"], false));
        assert_eq!(
            list(&["-r", "x", "d/sub/link"]).0,
            named(&["d/sub/link"], false)
        );
        assert_eq!(list(&["-r", "x", "-"]).0, named(&["-"], false));
        assert_eq!(list(&["x", "d"]).0, named(&["d"], false));
        // With no operand, the working directory, named relative to it: a
        // file named `-` there is found in a directory, so it isn't stdin.
        std::fs::write(root.join("-"), "x\n").unwrap();
        let (files, errors) = list(&["-r", "x"]);
        assert_eq!(files, named(&["-", "d/f", "d/sub/g"], true));
        assert!(errors.is_empty());
        let (files, errors) = list(&["-r", "x", "missing"]);
        assert_eq!(files, named(&["missing"], false));
        assert!(errors.is_empty(), "reading it reports the error");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parses_recursion_context_and_only_matching() {
        let o = opts(&["-rnA2", "-B", "3", "-o", "x"]);
        assert!(o.recursive && !o.dereference && o.line_number && o.only_matching);
        assert_eq!(o.context(), (3, 2));
        assert!(opts(&["-R", "x"]).dereference);
        assert_eq!(opts(&["-C1", "x"]).context(), (1, 1));
        assert_eq!(
            opts(&["--context=4", "--after-context", "1", "x"]).context(),
            (4, 1)
        );
        assert_eq!(opts(&["-n3", "x"]).context(), (3, 3));
        assert!(!opts(&["x"]).has_context());
        assert!(Opts::parse(&["-Ax".to_owned(), "x".to_owned()]).is_err());
    }

    #[test]
    fn regex_applies_fixed_word_line_and_case() {
        let m = |args: &[&str], line: &str| opts(args).regex().unwrap().is_match(line);
        assert!(m(&["a.c"], "abc"));
        assert!(!m(&["-F", "a.c"], "abc"));
        assert!(m(&["-F", "a.c"], "xa.cx"));
        assert!(!m(&["-w", "ab"], "abc"));
        assert!(m(&["-w", "ab"], "x ab y"));
        assert!(!m(&["-x", "ab"], "abc"));
        assert!(m(&["-i", "ABC"], "xabcx"));
        assert!(m(&["-e", "zz", "-e", "b"], "abc"));
    }
}
