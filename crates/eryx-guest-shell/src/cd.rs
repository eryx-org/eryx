//! `cd`, as brush's, but saying why it failed the way bash does:
//! `cd: DIR: No such file or directory` rather than brush's generic
//! `error: cd: i/o error: No such file or directory (os error 44)`, so a
//! script (or an agent reading its output) sees which directory and why.

use std::io::Write as _;

use brush_core::commands::CommandArg;
use brush_core::error::{ConvertibleToExitCode as _, ErrorKind};
use brush_core::{ExecutionContext, ExecutionResult, builtins};

use crate::Ext;

thread_local! {
    /// Brush's own `cd`, which does the work (the guest is single-threaded).
    static BRUSH_CD: builtins::Registration<Ext> =
        brush_builtins::default_builtins::<Ext>(brush_builtins::BuiltinSet::BashMode)
            .remove("cd")
            .expect("brush has a cd builtin");
}

fn brush_cd() -> builtins::Registration<Ext> {
    BRUSH_CD.with(Clone::clone)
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
        let mut stderr = context.stderr();
        let dir = match target(&self.args, |name| {
            context.shell.env_str(name).map(|v| v.to_string())
        }) {
            Ok(dir) => dir,
            // Brush's cd would say this too, but without cd's name.
            Err(unset) => {
                writeln!(stderr, "cd: {unset} not set")?;
                return Ok(ExecutionResult::general_error());
            }
        };
        // A registration's args start with the name it's invoked under.
        let args = std::iter::once(CommandArg::String(context.command_name.clone()))
            .chain(self.args)
            .collect();
        let e = match brush_cd().execute(context, args).await {
            // A fatal error ends the shell as brush means it to.
            Err(e) if !e.is_fatal() => e,
            done => return done,
        };
        // Brush's cd has wrapped its error in its name already; say it once,
        // with the directory when there is one, and exit as brush would.
        let e = innermost(&e);
        match reason(e) {
            Some(reason) => writeln!(stderr, "cd: {dir}: {reason}")?,
            None => writeln!(stderr, "cd: {e}")?,
        }
        Ok(e.as_exit_code().into())
    }
}

/// The directory `cd` was asked for, as bash names it when it fails: the
/// operand as given, `$OLDPWD` for `-`, `$HOME` for none; or the variable
/// that would name it but isn't set.
fn target(
    args: &[CommandArg],
    env: impl Fn(&str) -> Option<String>,
) -> Result<String, &'static str> {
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
    match dir {
        None => env("HOME").ok_or("HOME"),
        Some(dir) if dir == "-" => env("OLDPWD").ok_or("OLDPWD"),
        Some(dir) => Ok(dir),
    }
}

/// `e` without the builtin-name wrappers brush puts around a builtin's
/// error, one per builtin it passes through.
fn innermost(mut e: &brush_core::Error) -> &brush_core::Error {
    while let ErrorKind::BuiltinError(inner, _) = e.kind() {
        let inner: &dyn std::error::Error = &**inner;
        match inner.downcast_ref::<brush_core::Error>() {
            Some(inner) => e = inner,
            None => break,
        }
    }
    e
}

/// Why changing directory failed, in bash's words where bash has them and
/// otherwise the I/O error's own, without its `(os error N)`; `None` for an
/// error that isn't about the directory.
fn reason(e: &brush_core::Error) -> Option<String> {
    if let ErrorKind::NotADirectory(_) = e.kind() {
        return Some("Not a directory".to_owned());
    }
    let io = e.as_io_error()?;
    Some(match io.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".to_owned(),
        std::io::ErrorKind::NotADirectory => "Not a directory".to_owned(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_owned(),
        _ => {
            let text = io.to_string();
            match io.raw_os_error() {
                Some(code) => text
                    .strip_suffix(&format!(" (os error {code})"))
                    .unwrap_or(&text)
                    .to_owned(),
                None => text,
            }
        }
    })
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
        assert_eq!(target(&args(&["x"]), env).as_deref(), Ok("x"));
        assert_eq!(target(&args(&["-P", "x/y"]), env).as_deref(), Ok("x/y"));
        assert_eq!(target(&args(&["--", "-x"]), env).as_deref(), Ok("-x"));
        assert_eq!(target(&args(&["-"]), env).as_deref(), Ok("$OLDPWD"));
        assert_eq!(target(&args(&[]), env).as_deref(), Ok("$HOME"));
        assert_eq!(target(&args(&["-L"]), |_| None), Err("HOME"));
        assert_eq!(target(&args(&["-"]), |_| None), Err("OLDPWD"));
    }

    #[test]
    fn failures_get_bashs_words() {
        let io = |kind| brush_core::Error::from(std::io::Error::from(kind));
        let said = |e: &brush_core::Error| reason(innermost(e));
        assert_eq!(
            said(&io(std::io::ErrorKind::NotFound)).as_deref(),
            Some("No such file or directory")
        );
        assert_eq!(
            said(&io(std::io::ErrorKind::PermissionDenied)).as_deref(),
            Some("Permission denied")
        );
        let not_dir = || brush_core::Error::from(ErrorKind::NotADirectory("/f".into()));
        assert_eq!(said(&not_dir()).as_deref(), Some("Not a directory"));
        let wrapped =
            brush_core::Error::from(ErrorKind::BuiltinError(Box::new(not_dir()), "cd".into()));
        assert_eq!(said(&wrapped).as_deref(), Some("Not a directory"));
        // Another errno keeps its own text, without the `(os error N)`.
        let eloop = brush_core::Error::from(std::io::Error::from_raw_os_error(40));
        let text = said(&eloop).unwrap();
        assert!(!text.contains("os error"), "{text}");
        assert!(!text.is_empty());
        // Not about the directory: no reason, so it's reported as it is.
        let other = brush_core::Error::from(ErrorKind::BadSubstitution("x".into()));
        assert_eq!(said(&other), None);
    }
}
