//! The `which` builtin. The host's commands aren't files: they're in the
//! shell's command table as `/eryx/bin/NAME` (see `register_builtins`), so a
//! `which` that scans `$PATH` would find none of them. This one looks in the
//! table first, then `$PATH`, where any regular file counts (WASI has no
//! execute bit, and the shell runs any file). Like GNU `which`, it doesn't
//! report builtins, functions or aliases: that's `type`'s job.

use std::io::Write as _;
use std::path::PathBuf;

use brush_core::{ExecutionContext, ExecutionResult, Shell, ShellExtensions, builtins};

const HELP: &str = "\
Usage: which [-a] NAME...
Print the path of the command each NAME runs: a host command in the command
table (/eryx/bin/NAME), or a file in a $PATH directory. A NAME with a '/' is
printed if it's a file.

  -a, --all      print every match, not just the first
      --help     display this help and exit
      --version  output version information and exit

Exits 0 if every NAME was found, 1 if any wasn't (or none was given), and 2
on a bad option.
";

/// What `which` was asked to do.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Help,
    Version,
    Find { all: bool, names: Vec<String> },
}

/// Parse `which`'s arguments. Options may come anywhere before `--`.
fn parse(args: &[String]) -> Result<Request, String> {
    let mut all = false;
    let mut names = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" => return Ok(Request::Help),
            "--version" => return Ok(Request::Version),
            "--all" => all = true,
            "--" => {
                names.extend(args.by_ref().cloned());
                break;
            }
            _ if arg.starts_with("--") => return Err(format!("unrecognized option '{arg}'")),
            _ if arg.starts_with('-') && arg.len() > 1 => {
                if let Some(c) = arg[1..].chars().find(|&c| c != 'a') {
                    return Err(format!("invalid option -- '{c}'"));
                }
                all = true;
            }
            _ => names.push(arg.clone()),
        }
    }
    Ok(Request::Find { all, names })
}

/// Where `name` is: its command table entry (a host command, or a file the
/// shell has run and hashed), then the files of that name in `$PATH`.
fn locate<SE: ShellExtensions>(shell: &Shell<SE>, name: &str, all: bool) -> Vec<PathBuf> {
    if name.contains('/') {
        // A file, or a host command's table path (`which "$(which ls)"`),
        // which runs too but isn't a file.
        let path = shell.absolute_path(name);
        let host_command = path.starts_with(crate::COMMAND_DIR)
            && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                shell.program_location_cache().get(n).as_deref() == Some(path.as_path())
            });
        return if host_command || path.is_file() {
            vec![PathBuf::from(name)]
        } else {
            vec![]
        };
    }
    // A hashed file may since have gone; a host command is never a file.
    let cached = shell
        .program_location_cache()
        .get(name)
        .filter(|path| path.starts_with(crate::COMMAND_DIR) || path.is_file());
    let mut found: Vec<PathBuf> = Vec::new();
    for path in cached
        .into_iter()
        .chain(shell.find_executables_in_path(name))
    {
        if !found.contains(&path) {
            found.push(path);
            if !all {
                break;
            }
        }
    }
    found
}

pub(crate) struct WhichCommand {
    args: Vec<String>,
}

impl builtins::ParseArgs for WhichCommand {
    fn content(
        name: &str,
        content_type: builtins::ContentType,
        _options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        match content_type {
            builtins::ContentType::DetailedHelp | builtins::ContentType::ManPage => {
                Ok(HELP.to_owned())
            }
            _ => Ok(format!("{name} - locate a command")),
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

impl<SE: ShellExtensions> builtins::Builtin<SE> for WhichCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        let (all, names) = match parse(&self.args) {
            Ok(Request::Find { all, names }) => (all, names),
            Ok(Request::Help) => {
                write!(context.stdout(), "{HELP}")?;
                return Ok(ExecutionResult::success());
            }
            Ok(Request::Version) => {
                writeln!(context.stdout(), "which (eryx shell builtin)")?;
                return Ok(ExecutionResult::success());
            }
            Err(e) => {
                writeln!(context.stderr(), "which: {e}\nUsage: which [-a] NAME...")?;
                return Ok(ExecutionResult::new(2));
            }
        };
        // Like Debian's `which`, no names is a failure, silently.
        let mut code = u8::from(names.is_empty());
        let mut stdout = context.stdout();
        for name in &names {
            let found = locate(context.shell, name, all);
            if found.is_empty() {
                code = 1;
            }
            for path in found {
                writeln!(stdout, "{}", path.display())?;
            }
        }
        Ok(ExecutionResult::new(code))
    }
}

#[cfg(test)]
mod tests {
    use super::{Request, parse};

    fn parse_line(line: &str) -> Result<Request, String> {
        parse(
            &line
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    }

    fn find(all: bool, names: &[&str]) -> Result<Request, String> {
        Ok(Request::Find {
            all,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        })
    }

    #[test]
    fn which_takes_names_and_all() {
        assert_eq!(parse_line(""), find(false, &[]));
        assert_eq!(parse_line("ls cat"), find(false, &["ls", "cat"]));
        assert_eq!(parse_line("-a ls"), find(true, &["ls"]));
        assert_eq!(parse_line("ls --all cat"), find(true, &["ls", "cat"]));
        assert_eq!(parse_line("-aa ls"), find(true, &["ls"]));
        assert_eq!(parse_line("-- -a -"), find(false, &["-a", "-"]));
        assert_eq!(parse_line("- ls"), find(false, &["-", "ls"]));
        assert_eq!(parse_line("ls --help"), Ok(Request::Help));
        assert_eq!(parse_line("--version"), Ok(Request::Version));
        assert_eq!(
            parse_line("-ax ls"),
            Err("invalid option -- 'x'".to_owned())
        );
        assert_eq!(
            parse_line("--bogus"),
            Err("unrecognized option '--bogus'".to_owned())
        );
    }
}
