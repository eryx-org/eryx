//! `cd`, as brush's, but saying why it failed the way bash does:
//! `cd: DIR: No such file or directory` rather than brush's generic
//! `error: cd: i/o error: No such file or directory (os error 44)`, so a
//! script (or an agent reading its output) sees which directory and why.

use std::io::Write as _;

use brush_core::commands::CommandArg;
use brush_core::{ExecutionContext, ExecutionResult, builtins, error::ErrorKind};

use crate::Ext;

/// Brush's own `cd`, which does the work.
fn brush_cd() -> builtins::Registration<Ext> {
    // ponytail: builds brush's builtin table per call (a few dozen entries,
    // cheap next to the change of directory); cache it if cd ever shows up.
    brush_builtins::default_builtins::<Ext>(brush_builtins::BuiltinSet::BashMode)
        .remove("cd")
        .expect("brush has a cd builtin")
}

pub(crate) struct CdCommand {
    args: Vec<CommandArg>,
}

impl builtins::ParseArgs for CdCommand {
    fn content(
        name: &str,
        content_type: builtins::ContentType,
        options: &builtins::ContentOptions,
    ) -> Result<String, brush_core::Error> {
        brush_cd().content(name, content_type, options)
    }

    fn parse(invocation: builtins::Invocation<'_>) -> Result<Self, builtins::UsageError> {
        Ok(Self {
            args: invocation.into_args(),
        })
    }
}

impl builtins::Builtin<Ext> for CdCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, Ext>,
    ) -> Result<ExecutionResult, Self::Error> {
        let dir = target(&self.args, |name| {
            context.shell.env_str(name).map(|v| v.to_string())
        });
        let mut stderr = context.stderr();
        // A registration's args start with the name it's invoked under.
        let args = std::iter::once(CommandArg::String(context.command_name.clone()))
            .chain(self.args)
            .collect();
        match brush_cd().execute(context, args).await {
            Err(e) => match (reason(&e), dir) {
                (Some(reason), Some(dir)) => {
                    writeln!(stderr, "cd: {dir}: {reason}")?;
                    Ok(ExecutionResult::general_error())
                }
                _ => Err(e),
            },
            ok => ok,
        }
    }
}

/// The directory `cd` was asked for, as bash names it when it fails: the
/// operand as given, `$OLDPWD` for `-`, `$HOME` for none.
fn target(args: &[CommandArg], env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut operands = false;
    let mut dir = None;
    for arg in args {
        let arg = arg.to_string();
        if !operands && arg == "--" {
            operands = true;
        } else if operands || arg == "-" || !arg.starts_with('-') {
            dir = Some(arg);
        }
    }
    match dir.as_deref() {
        None => env("HOME"),
        Some("-") => env("OLDPWD"),
        Some(_) => dir,
    }
}

/// Why `e` failed, in bash's words, for the failures a change of directory
/// has; `None` for anything else, which brush reports as it does.
fn reason(mut e: &brush_core::Error) -> Option<&'static str> {
    // Brush wraps a builtin's error in its name, once per builtin it passes.
    while let ErrorKind::BuiltinError(inner, _) = e.kind() {
        let inner: &dyn std::error::Error = &**inner;
        match inner.downcast_ref::<brush_core::Error>() {
            Some(inner) => e = inner,
            None => break,
        }
    }
    if let ErrorKind::NotADirectory(_) = e.kind() {
        return Some("Not a directory");
    }
    match e.as_io_error()?.kind() {
        std::io::ErrorKind::NotFound => Some("No such file or directory"),
        std::io::ErrorKind::NotADirectory => Some("Not a directory"),
        std::io::ErrorKind::PermissionDenied => Some("Permission denied"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(args: &[&str]) -> Vec<CommandArg> {
        args.iter()
            .map(|a| CommandArg::String((*a).into()))
            .collect()
    }

    #[test]
    fn the_target_is_named_as_bash_names_it() {
        let env = |name: &str| Some(format!("${name}"));
        assert_eq!(target(&args(&["x"]), env).as_deref(), Some("x"));
        assert_eq!(target(&args(&["-P", "x/y"]), env).as_deref(), Some("x/y"));
        assert_eq!(target(&args(&["--", "-x"]), env).as_deref(), Some("-x"));
        assert_eq!(target(&args(&["-"]), env).as_deref(), Some("$OLDPWD"));
        assert_eq!(target(&args(&[]), env).as_deref(), Some("$HOME"));
        assert_eq!(target(&args(&["-L"]), |_| None), None);
    }

    #[test]
    fn failures_get_bashs_words() {
        let io = |kind| brush_core::Error::from(std::io::Error::from(kind));
        assert_eq!(
            reason(&io(std::io::ErrorKind::NotFound)),
            Some("No such file or directory")
        );
        assert_eq!(
            reason(&io(std::io::ErrorKind::PermissionDenied)),
            Some("Permission denied")
        );
        let not_dir = || brush_core::Error::from(ErrorKind::NotADirectory("/f".into()));
        assert_eq!(reason(&not_dir()), Some("Not a directory"));
        let wrapped =
            brush_core::Error::from(ErrorKind::BuiltinError(Box::new(not_dir()), "cd".into()));
        assert_eq!(reason(&wrapped), Some("Not a directory"));
        assert_eq!(reason(&io(std::io::ErrorKind::Other)), None);
    }
}
