//! `grep`: print lines matching a pattern, ported from conch-shell and
//! included under eryx's licence (MIT OR Apache-2.0) by its author.
//!
//! ```text
//! grep [-vinclLHhqsEFwxorRaI] [-m NUM] [-A NUM] [-B NUM] [-C NUM] [-NUM]
//!      [--include=GLOB] [--exclude=GLOB] [--exclude-dir=GLOB]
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
//! `-o` prints each match on its own line, the longest where patterns
//! overlap. `--include`, `--exclude` and `--exclude-dir` filter by name, and
//! a symlink back to a directory being searched is skipped as a loop. A file
//! with a NUL is binary: a match in it is reported, not printed, unless
//! `-a`; `-I` skips it. Files are searched in name order.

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
                "grep [-vinclLHhqsEFwxorRaI] [-m NUM] [-A NUM] [-B NUM] [-C NUM] \
                    [--include=GLOB] [--exclude=GLOB] [--exclude-dir=GLOB] \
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
        let matcher = match opts.matcher() {
            Ok(m) => m,
            Err(e) => {
                writeln!(context.stderr(), "grep: {e}")?;
                return Ok(ExecutionResult::new(2));
            }
        };

        let resolve = |path: &str| context.shell.absolute_path(path);
        let found = inputs(&opts, &resolve);
        let mut failed = !found.errors.is_empty();
        if !opts.no_messages {
            for e in found.errors.iter().chain(&found.warnings) {
                writeln!(context.stderr(), "grep: {e}")?;
            }
        }
        let mut matched = false;
        let mut out = context.stdout();
        let mut err = context.stderr();
        // Whether anything was printed yet, for the `--` between groups.
        let mut printed = false;
        for (file, in_directory) in &found.files {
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
                        writeln!(err, "grep: {file}: {e}")?;
                    }
                    continue;
                }
            };
            let name = if stdin { "(standard input)" } else { file };
            let input = Input {
                data: &data,
                name,
                show_name,
            };
            matched |= search(&input, &matcher, &opts, &mut out, &mut err, &mut printed)?;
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

/// One input to search.
struct Input<'a> {
    data: &'a [u8],
    /// Its name, `(standard input)` for stdin.
    name: &'a str,
    /// Whether its lines are printed with its name.
    show_name: bool,
}

/// The patterns: `any` to select lines, and `each` (one per pattern) for
/// `-o`, which prints the longest of the matches that start first.
struct Matcher {
    any: regex_lite::Regex,
    each: Vec<regex_lite::Regex>,
}

impl Matcher {
    fn is_match(&self, line: &str) -> bool {
        self.any.is_match(line)
    }

    /// The non-empty matches in `line`, left to right: at each place, the
    /// longest any pattern makes, as GNU's leftmost-longest matching.
    // ponytail: alternation inside one pattern (`-E 'a|ab'`) is still
    // leftmost-first, as regex-lite is; that needs a leftmost-longest engine.
    fn matches(&self, line: &str) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let mut at = 0;
        while at <= line.len() {
            let best = self
                .each
                .iter()
                .filter_map(|re| re.find_at(line, at))
                .min_by_key(|m| (m.start(), std::cmp::Reverse(m.end())));
            let Some(m) = best else { break };
            if m.is_empty() {
                // Empty matches print nothing: look on from the next char.
                at = line[m.start()..]
                    .chars()
                    .next()
                    .map_or(line.len() + 1, |c| m.start() + c.len_utf8());
                continue;
            }
            found.push((m.start(), m.end()));
            at = m.end();
        }
        found
    }
}

/// The offset in `line` of `offset` in its lossy UTF-8 decoding, where each
/// invalid sequence reads as one U+FFFD (three bytes): matches are found in
/// the decoding, and printed from the line.
fn line_offset(line: &[u8], offset: usize) -> usize {
    let (mut decoded, mut original) = (0, 0);
    for chunk in line.utf8_chunks() {
        let valid = chunk.valid().len();
        if offset <= decoded + valid {
            return original + offset - decoded;
        }
        decoded += valid;
        original += valid;
        let invalid = chunk.invalid().len();
        if invalid > 0 {
            if offset <= decoded {
                return original;
            }
            decoded += char::REPLACEMENT_CHARACTER.len_utf8();
            original += invalid;
        }
    }
    original
}

/// Search one input, printing what the options ask for; whether a line
/// matched. `printed` says whether any line was printed yet, by this input
/// or one before it, so a group of context lines can be set apart. Lines
/// are read one at a time, keeping only the `-B` context held back.
fn search(
    input: &Input<'_>,
    matcher: &Matcher,
    opts: &Opts,
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
    printed: &mut bool,
) -> std::io::Result<bool> {
    // As GNU grep: a NUL makes a file binary; `-I` skips it, and otherwise
    // a match in it is reported, not printed.
    let binary = !opts.text && input.data.contains(&0);
    let skip = binary && opts.skip_binary;
    let print_lines =
        !(opts.quiet || opts.files_with_matches || opts.files_without_match || opts.count);
    let (before, after) = opts.context();
    let separator = opts
        .group_separator
        .as_deref()
        .filter(|_| opts.has_context());
    let name = input.show_name.then_some(input.name);
    let prefix = |out: &mut dyn std::io::Write, number: usize, mark: char| {
        if let Some(name) = name {
            write!(out, "{name}{mark}")?;
        }
        if opts.line_number {
            write!(out, "{number}{mark}")?;
        }
        Ok::<_, std::io::Error>(())
    };
    let mut count = 0usize;
    // The last line printed (context included), how many lines of context
    // after a match are still to print, and the lines before one held back.
    let (mut last, mut after_left) = (None::<usize>, 0usize);
    let mut held: std::collections::VecDeque<(usize, &[u8])> = std::collections::VecDeque::new();
    for (i, line) in lines(input.data).enumerate() {
        if skip {
            break;
        }
        let done = opts.max_count.is_some_and(|max| count >= max);
        let text = String::from_utf8_lossy(line);
        let selected = !done && matcher.is_match(&text) != opts.invert;
        if !selected {
            if print_lines && after_left > 0 {
                // Context, `-o` suppressing it, but counting it as printed.
                after_left -= 1;
                if !opts.only_matching {
                    prefix(out, i + 1, '-')?;
                    out.write_all(line)?;
                    out.write_all(b"\n")?;
                }
                last = Some(i);
            } else if done {
                break;
            } else if before > 0 {
                if held.len() == before {
                    held.pop_front();
                }
                held.push_back((i, line));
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
        if binary {
            writeln!(err, "grep: {}: binary file matches", input.name)?;
            break;
        }
        let first = held.front().map_or(i, |&(j, _)| j);
        if let Some(separator) = separator
            && *printed
            && last.is_none_or(|l| first > l + 1)
        {
            writeln!(out, "{separator}")?;
        }
        for (j, context) in held.drain(..) {
            if !opts.only_matching {
                prefix(out, j + 1, '-')?;
                out.write_all(context)?;
                out.write_all(b"\n")?;
            }
        }
        if opts.only_matching {
            // Nothing for an inverted match.
            if !opts.invert {
                for (start, end) in matcher.matches(&text) {
                    prefix(out, i + 1, ':')?;
                    // The match as it was in the line, invalid UTF-8 included.
                    out.write_all(&line[line_offset(line, start)..line_offset(line, end)])?;
                    out.write_all(b"\n")?;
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
    let shown = input.name;
    match name {
        _ if opts.files_with_matches && count > 0 => writeln!(out, "{shown}")?,
        _ if opts.files_without_match && count == 0 => writeln!(out, "{shown}")?,
        Some(name) if opts.count => writeln!(out, "{name}:{count}")?,
        None if opts.count => writeln!(out, "{count}")?,
        _ => {}
    }
    Ok(count > 0)
}

/// Deepest a recursive search goes.
const MAX_DEPTH: usize = 256;

/// What a search's operands expand to.
#[derive(Debug, Default)]
struct Found {
    /// Each file, with whether it was found in a directory (so its name shows).
    files: Vec<(String, bool)>,
    /// Problems that make the exit status 2.
    errors: Vec<String>,
    /// Problems that don't: symlink loops skipped.
    warnings: Vec<String>,
}

/// The files to search, resolving paths with `resolve`: operands, and with
/// `-r` the files under directories, filtered by `--include`, `--exclude`
/// and `--exclude-dir`.
fn inputs(opts: &Opts, resolve: &dyn Fn(&str) -> std::path::PathBuf) -> Found {
    let mut found = Found::default();
    if opts.files.is_empty() {
        if opts.recursive {
            let real = normalize(&resolve("."));
            walk(opts, "", ".", &mut vec![real], resolve, &mut found);
        } else {
            found.files.push(("-".to_owned(), false));
        }
    }
    for file in &opts.files {
        if file == "-" {
            found.files.push((file.clone(), false));
            continue;
        }
        // An operand is followed, a symlink included.
        if opts.recursive && std::fs::metadata(resolve(file)).is_ok_and(|m| m.is_dir()) {
            if !opts.dir_excluded(&operand_names(file)) {
                let real = real_path(&resolve(file));
                walk(opts, file, file, &mut vec![real], resolve, &mut found);
            }
        } else if opts.file_included(&operand_names(file)) {
            found.files.push((file.clone(), false));
        }
    }
    found
}

/// The names an operand's globs are matched against, as GNU's are: the
/// whole operand, and each suffix after a `/`.
fn operand_names(operand: &str) -> Vec<&str> {
    let operand = operand.trim_end_matches('/');
    std::iter::once(operand)
        .chain(operand.match_indices('/').map(|(i, _)| &operand[i + 1..]))
        .collect()
}

/// Add the files under `dir` (read as `path`) to `found`, named under `dir`,
/// in name order: symlinks only with `-R`, and only regular files. `stack`
/// holds the real paths of the directories being walked, so a symlink back
/// to one of them is skipped as a loop.
fn walk(
    opts: &Opts,
    dir: &str,
    path: &str,
    stack: &mut Vec<std::path::PathBuf>,
    resolve: &dyn Fn(&str) -> std::path::PathBuf,
    found: &mut Found,
) {
    let shown = if dir.is_empty() { "." } else { dir };
    if stack.len() > MAX_DEPTH {
        found
            .errors
            .push(format!("{shown}: directories nested too deeply"));
        return;
    }
    let mut names: Vec<String> = match std::fs::read_dir(resolve(path)) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) => return found.errors.push(format!("{shown}: {e}")),
    };
    names.sort();
    for name in names {
        let join = |base: &str| match base {
            "" => name.clone(),
            b if b.ends_with('/') => format!("{b}{name}"),
            b => format!("{b}/{name}"),
        };
        let (child, child_path) = (join(dir), join(path));
        let at = resolve(&child_path);
        let Some(parent) = stack.last() else { return };
        let mut real = parent.join(&name);
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() && !opts.dereference => continue,
            Ok(m) if m.file_type().is_symlink() => {
                real = real_path(&real);
                std::fs::metadata(&at)
            }
            other => other,
        };
        match meta {
            Ok(m) if m.is_dir() => {
                if opts.dir_excluded(&[&name]) {
                    continue;
                }
                if stack.contains(&real) {
                    found
                        .warnings
                        .push(format!("{child}: warning: recursive directory loop"));
                    continue;
                }
                stack.push(real);
                walk(opts, &child, &child_path, stack, resolve, found);
                stack.pop();
            }
            Ok(m) if m.is_file() => {
                if opts.file_included(&[&name]) {
                    found.files.push((child, true));
                }
            }
            Ok(_) => {}
            Err(e) => found.errors.push(format!("{child}: {e}")),
        }
    }
}

/// `path` with its symlinks followed (at most 40, as Linux), each resolved
/// against where it is, and `.` and `..` resolved without reading the
/// filesystem: WASI has neither `canonicalize` nor inode numbers.
fn real_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut path = normalize(path);
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else {
            break;
        };
        let base = path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        path = normalize(&base.join(target));
    }
    path
}

/// `path` with `.` and `..` resolved lexically.
fn normalize(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Whether `name` matches the shell-style `glob`: `*`, `?`, `[...]` (`!` or
/// `^` negating, `a-z` ranges) and `\` escaping the next character.
fn glob_matches(glob: &[u8], name: &[u8]) -> bool {
    match glob.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| glob_matches(rest, &name[i..])),
        Some((b'?', rest)) => !name.is_empty() && glob_matches(rest, &name[1..]),
        Some((b'[', rest)) => {
            let Some((&c, tail)) = name.split_first() else {
                return false;
            };
            let (negated, set) = match rest.split_first() {
                Some((b'!' | b'^', set)) => (true, set),
                _ => (false, rest),
            };
            // `]` first in the set is a member; the set ends at the next.
            let Some(end) = set.iter().skip(1).position(|&b| b == b']').map(|p| p + 1) else {
                // No closing `]`: a literal `[`.
                return c == b'[' && glob_matches(rest, tail);
            };
            let (members, after) = (&set[..end], &set[end + 1..]);
            let mut hit = false;
            let mut i = 0;
            while i < members.len() {
                if i + 2 < members.len() && members[i + 1] == b'-' {
                    hit |= (members[i]..=members[i + 2]).contains(&c);
                    i += 3;
                } else {
                    hit |= members[i] == c;
                    i += 1;
                }
            }
            hit != negated && glob_matches(after, tail)
        }
        Some((b'\\', rest)) if !rest.is_empty() => {
            name.first() == rest.first() && glob_matches(&rest[1..], &name[1..])
        }
        Some((&g, rest)) => name.first() == Some(&g) && glob_matches(rest, &name[1..]),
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
    /// `-a`: binary files are searched as text.
    text: bool,
    /// `-I`: binary files are taken not to match.
    skip_binary: bool,
    /// `--include` (true) and `--exclude` (false) globs, in order.
    file_globs: Vec<(bool, String)>,
    /// `--exclude-dir` globs.
    dir_globs: Vec<String>,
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
                    "text" => opts.text = true,
                    "binary-files" => match value()?.as_str() {
                        "binary" => (opts.text, opts.skip_binary) = (false, false),
                        "text" => (opts.text, opts.skip_binary) = (true, false),
                        "without-match" => (opts.text, opts.skip_binary) = (false, true),
                        _ => return Err("invalid argument for --binary-files".into()),
                    },
                    "include" => opts.file_globs.push((true, value()?)),
                    "exclude" => opts.file_globs.push((false, value()?)),
                    "exclude-dir" => opts.dir_globs.push(value()?),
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
                    'a' => opts.text = true,
                    'I' => opts.skip_binary = true,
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

    /// Whether a file of one of `names` (see [`operand_names`]) is searched:
    /// the last `--include` or `--exclude` that matches decides, and with
    /// none, it is unless the first of them is an `--include`.
    fn file_included(&self, names: &[&str]) -> bool {
        let matches = |glob: &str| {
            names
                .iter()
                .any(|n| glob_matches(glob.as_bytes(), n.as_bytes()))
        };
        match self.file_globs.iter().rev().find(|(_, glob)| matches(glob)) {
            Some(&(include, _)) => include,
            None => !self.file_globs.first().is_some_and(|&(include, _)| include),
        }
    }

    /// Whether a directory of one of `names` is skipped by `--exclude-dir`.
    fn dir_excluded(&self, names: &[&str]) -> bool {
        self.dir_globs.iter().any(|glob| {
            names
                .iter()
                .any(|n| glob_matches(glob.as_bytes(), n.as_bytes()))
        })
    }

    /// Each pattern as a regex, with the options applied.
    fn patterns(&self) -> Vec<String> {
        self.patterns
            .iter()
            // A newline separates patterns, as in GNU grep.
            .flat_map(|p| p.split('\n'))
            .map(|p| {
                let mut p = if self.fixed {
                    regex_lite::escape(p)
                } else if self.extended {
                    p.to_owned()
                } else {
                    bre_to_ere(p)
                };
                if self.word {
                    p = format!(r"\b(?:{p})\b");
                }
                if self.line {
                    p = format!("^(?:{p})$");
                }
                format!("(?:{p})")
            })
            .collect()
    }

    fn build(&self, pattern: &str) -> Result<regex_lite::Regex, regex_lite::Error> {
        regex_lite::RegexBuilder::new(pattern)
            .case_insensitive(self.ignore_case)
            .build()
    }

    /// One regex for all patterns, with the options applied.
    fn regex(&self) -> Result<regex_lite::Regex, regex_lite::Error> {
        self.build(&self.patterns().join("|"))
    }

    fn matcher(&self) -> Result<Matcher, regex_lite::Error> {
        Ok(Matcher {
            any: self.regex()?,
            each: self
                .patterns()
                .iter()
                .map(|p| self.build(p))
                .collect::<Result<_, _>>()?,
        })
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
        let (out, err) = grep_bytes(args, inputs);
        assert!(err.is_empty(), "{err}");
        String::from_utf8(out).unwrap()
    }

    /// What grep prints to stdout and stderr for `args` over `inputs`.
    fn grep_bytes(args: &[&str], inputs: &[(Option<&str>, &str)]) -> (Vec<u8>, String) {
        let o = opts(args);
        let matcher = o.matcher().unwrap();
        let (mut out, mut err, mut printed) = (Vec::new(), Vec::new(), false);
        for (name, data) in inputs {
            let input = Input {
                data: data.as_bytes(),
                name: name.unwrap_or("(standard input)"),
                show_name: name.is_some(),
            };
            search(&input, &matcher, &o, &mut out, &mut err, &mut printed).unwrap();
        }
        (out, String::from_utf8(err).unwrap())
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
        // By the matches' lengths, not the patterns'.
        assert_eq!(
            grep(&["-Eo", "-e", "a+", "-e", "[a]"], &[(None, "aaa\n")]),
            "aaa\n"
        );
        // A match is printed as it was, invalid UTF-8 included (GNU's in
        // the C locale).
        let o = opts(&["-o", "caf."]);
        let (mut out, mut err, mut printed) = (Vec::new(), Vec::new(), false);
        let input = Input {
            data: b"caf\xe9 x\n",
            name: "(standard input)",
            show_name: false,
        };
        search(
            &input,
            &o.matcher().unwrap(),
            &o,
            &mut out,
            &mut err,
            &mut printed,
        )
        .unwrap();
        assert_eq!(out, b"caf\xe9\n");
        // `a`, U+FFFD for each invalid byte, then `b`.
        assert_eq!(line_offset(b"a\xff\xfeb", 4), 2);
        assert_eq!(line_offset(b"a\xff\xfeb", 7), 3);
        assert_eq!(line_offset(b"a\xff\xfeb", 8), 4);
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
            let found = inputs(&opts(args), &resolve);
            (found.files, found.errors)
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

    /// Binary files (with a NUL), as GNU grep 3.12 treats them: a match is
    /// reported on stderr, not printed; `-a` searches them as text, `-I`
    /// takes them not to match; counts and file lists are as for text.
    #[test]
    fn binary_files_match_gnu() {
        let bin = (Some("bin"), "x\0y\n");
        assert_eq!(
            grep_bytes(&["x"], &[bin, (Some("txt"), "x\n")]),
            (
                b"txt:x\n".to_vec(),
                "grep: bin: binary file matches\n".to_owned()
            )
        );
        assert_eq!(
            grep_bytes(&["-A1", "a"], &[(None, "a\nx\0\n")]),
            (
                Vec::new(),
                "grep: (standard input): binary file matches\n".to_owned()
            )
        );
        assert_eq!(
            grep_bytes(&["-o", "x"], &[bin]).1,
            "grep: bin: binary file matches\n"
        );
        assert_eq!(grep_bytes(&["-a", "x"], &[bin]).0, b"bin:x\0y\n");
        assert_eq!(grep(&["-c", "x"], &[(None, "x\0y\nx\n")]), "2\n");
        assert_eq!(grep(&["-l", "x"], &[bin]), "bin\n");
        assert_eq!(grep(&["q"], &[(None, "zz\0\n")]), "");
        assert_eq!(grep(&["-I", "x"], &[bin, (Some("txt"), "x\n")]), "txt:x\n");
        assert_eq!(grep(&["-I", "-c", "x"], &[(None, "x\0\n")]), "0\n");
        assert_eq!(grep(&["-I", "-L", "x"], &[bin]), "bin\n");
        assert_eq!(grep(&["-I", "-l", "x"], &[bin]), "");
        assert_eq!(grep(&["--binary-files=text", "-c", "x"], &[bin]), "bin:1\n");
    }

    /// `--include`, `--exclude` and `--exclude-dir`, as GNU grep 3.12 reads
    /// them: on names in a directory and on operands (or their suffixes
    /// after a `/`), the last matching file glob winning.
    #[test]
    fn recursive_filters_match_gnu() {
        let root = std::env::temp_dir().join(format!("eryx-grep-filters-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["e/src", "e/node_modules"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["e/src/a.rs", "e/src/b.txt", "e/node_modules/c.rs"] {
            std::fs::write(root.join(file), "x\n").unwrap();
        }
        let resolve = |path: &str| root.join(path);
        let list = |args: &[&str]| -> Vec<String> {
            inputs(&opts(args), &resolve)
                .files
                .into_iter()
                .map(|(f, _)| f)
                .collect()
        };
        assert_eq!(
            list(&["-r", "--include=*.rs", "x", "e"]),
            ["e/node_modules/c.rs", "e/src/a.rs"]
        );
        assert_eq!(list(&["-r", "--exclude=*.rs", "x", "e"]), ["e/src/b.txt"]);
        assert_eq!(
            list(&["-r", "--exclude-dir=node_modules", "x", "e"]),
            ["e/src/a.rs", "e/src/b.txt"]
        );
        assert!(list(&["-r", "--exclude-dir=e", "x", "e"]).is_empty());
        assert!(list(&["--exclude=*.rs", "x", "e/src/a.rs"]).is_empty());
        assert!(list(&["--include=*.txt", "x", "e/src/a.rs"]).is_empty());
        // A directory's glob is matched against its name, not a path.
        assert_eq!(
            list(&["-r", "--exclude-dir=e/node_modules", "x", "e"]).len(),
            3
        );
        assert_eq!(
            list(&["-r", "--include=*.rs", "--exclude=a*", "x", "e"]),
            ["e/node_modules/c.rs"]
        );
        assert_eq!(
            list(&["-r", "--exclude=a*", "--include=*.rs", "x", "e"]).len(),
            3
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `-R` skips a symlink back to a directory it's in, with GNU's warning,
    /// so two such links don't multiply the walk.
    #[test]
    fn symlink_loops_are_skipped() {
        let root = std::env::temp_dir().join(format!("eryx-grep-loops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("t/s")).unwrap();
        std::fs::write(root.join("t/s/f"), "x\n").unwrap();
        std::os::unix::fs::symlink("..", root.join("t/s/a")).unwrap();
        std::os::unix::fs::symlink("..", root.join("t/s/b")).unwrap();
        std::os::unix::fs::symlink("../../t", root.join("t/s/c")).unwrap();
        let resolve = |path: &str| root.join(path);
        let found = inputs(&opts(&["-R", "x", "t"]), &resolve);
        assert_eq!(found.files, [("t/s/f".to_owned(), true)]);
        assert_eq!(
            found.warnings,
            [
                "t/s/a: warning: recursive directory loop",
                "t/s/b: warning: recursive directory loop",
                "t/s/c: warning: recursive directory loop",
            ]
        );
        assert!(found.errors.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn globs_match_like_the_shell() {
        let m = |g: &str, n: &str| glob_matches(g.as_bytes(), n.as_bytes());
        assert!(m("*.rs", "a.rs") && !m("*.rs", "a.rsx"));
        assert!(m("a?c", "abc") && !m("a?c", "ac"));
        assert!(m("[ab]x", "bx") && !m("[!ab]x", "bx") && m("[^ab]x", "cx"));
        assert!(m("[a-c]", "b") && !m("[a-c]", "d"));
        assert!(m("[]]", "]") && m("\\*", "*") && !m("\\*", "a"));
        assert!(m("[", "[") && m("*", ""));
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
