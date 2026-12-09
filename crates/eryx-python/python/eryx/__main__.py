"""Eryx CLI: run Python, JavaScript or shell code in a WebAssembly sandbox.

Usage:
    python -m eryx                     # Interactive REPL
    python -m eryx script.py           # Execute a file
    python -m eryx -c 'print("hi")'   # Execute a string
    echo 'print("hi")' | python -m eryx -  # Execute from stdin
    python -m eryx serve               # Start MCP server
    python -m eryx factory upgrade OLD NEW  # Rebuild a saved factory

Examples:
    uvx --with pyeryx eryx -c 'import sys; print(sys.version)'
    uvx --with pyeryx eryx --timeout 5000 -c 'print("hello")'
    uvx --with pyeryx eryx --allow-host '*.example.com' -c 'import urllib.request; ...'
    uvx --with 'pyeryx[serve]' eryx serve --mcp
"""

from __future__ import annotations

import argparse
import os
import sys
import textwrap

import eryx

from eryx._cli import (
    add_sandbox_args,
    make_mcp_manager,
    make_net_config,
    make_resource_limits,
    make_volumes,
)
from eryx._oci import OciError
from eryx._oci import fetch as fetch_oci


def _parse_shell_command(spec: str) -> tuple[str, str]:
    """Parse a --shell-command spec: NAME=PATH."""
    name, sep, path = spec.partition("=")
    if not sep or not name or not path:
        raise argparse.ArgumentTypeError(f"invalid --shell-command '{spec}', expected NAME=PATH")
    return (name, path)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="eryx",
        description="Run Python, JavaScript or shell code in an Eryx WebAssembly sandbox.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=textwrap.dedent("""\
            examples:
              eryx                              interactive REPL
              eryx script.py                    execute a file
              eryx -c 'print("hello")'          execute a string
              echo 'print(1+1)' | eryx -        read code from stdin
              eryx --timeout 5000 script.py     set execution timeout
              eryx --net -c 'import requests'   allow any public host
              eryx --allow-host api.x.com ...   allow only api.x.com
              eryx -s numpy.cwasm script.py     run in a custom precompiled runtime
              eryx -l shell -c 'echo hi'        run shell code (pyeryx[shell])
              eryx --shell-command rg=rg.wasm -c 'rg foo'
                                                shell code with a WASI command
              eryx --shell-command rg=oci://ghcr.io/eryx-org/commands/eryx/rg:15.1.0-r.2 \\
                   -c 'rg foo'                  ... fetched from a registry
              eryx -l javascript script.js      run JavaScript (pyeryx[javascript])
              eryx serve                        start MCP server
              eryx serve --mcp                  MCP server with inner tools
              eryx factory upgrade OLD NEW      rebuild a saved factory
        """),
    )

    parser.add_argument(
        "--version",
        action="version",
        version=f"%(prog)s {eryx.__version__}",
    )

    # --- code source (mutually exclusive) ---
    source = parser.add_mutually_exclusive_group()
    source.add_argument(
        "-c",
        metavar="CODE",
        dest="command",
        help="execute CODE and exit",
    )
    source.add_argument(
        "script",
        nargs="?",
        default=None,
        help="file to execute (use '-' for stdin)",
    )

    parser.add_argument(
        "-l",
        "--language",
        choices=["python", "javascript", "shell"],
        default=None,
        help="guest language (default: python, or shell with --shell-command); "
        "javascript and shell need their runtime, e.g. pip install "
        "'pyeryx[javascript]' or 'pyeryx[shell]'",
    )

    parser.add_argument(
        "--shell-command",
        action="append",
        default=[],
        type=_parse_shell_command,
        metavar="NAME=PATH",
        help="give the shell the WASI command (.wasm) at PATH as NAME; PATH may be "
        "oci://HOST/REPO:TAG or oci://HOST/REPO@sha256:<hex> to fetch it from a "
        "registry, anonymously (repeatable, implies --language shell)",
    )

    parser.add_argument(
        "-s",
        "--precompiled",
        metavar="PATH",
        default=None,
        help="run in the precompiled runtime (.cwasm) at PATH, for --language, e.g. one "
        "built by eryx-precompile with packages baked in, instead of the built-in one; "
        "only use files you trust, a precompiled runtime is native code",
    )

    add_sandbox_args(parser)

    return parser


def _write_stdout(chunk: bytes) -> None:
    """Stream stdout chunks to the terminal in real-time."""
    buf = getattr(sys.stdout, "buffer", None)
    if buf is not None:
        buf.write(chunk)
        buf.flush()
    else:
        sys.stdout.write(chunk.decode("utf-8", "replace"))
        sys.stdout.flush()


def _write_stderr(chunk: bytes) -> None:
    """Stream stderr chunks to the terminal in real-time."""
    buf = getattr(sys.stderr, "buffer", None)
    if buf is not None:
        buf.write(chunk)
        buf.flush()
    else:
        sys.stderr.write(chunk.decode("utf-8", "replace"))
        sys.stderr.flush()


def _run_once(code: str, args: argparse.Namespace, mcp_manager: object | None = None) -> int:
    """Execute code in a stateless Sandbox and print the result."""
    net = make_net_config(args)
    kwargs: dict = {
        "resource_limits": make_resource_limits(args),
        "runtime_path": args.precompiled,
        "language": args.language,
    }
    if net is not None:
        kwargs["network"] = net
        if args.language == "shell":
            # The shell reaches the network only through its commands.
            kwargs["child_network"] = "inherit"
    if args.volume:
        kwargs["volumes"] = make_volumes(args)
    if mcp_manager is not None:
        kwargs["mcp"] = mcp_manager

    # Stream output in real-time instead of buffering until completion
    kwargs["on_stdout"] = _write_stdout
    kwargs["on_stderr"] = _write_stderr

    try:
        if args.shell_command:
            kwargs["commands"] = {
                name: eryx.Command.from_file(fetch_oci(path[6:]) if path.startswith("oci://") else path)
                for name, path in args.shell_command
            }
        eryx.Sandbox(**kwargs).execute(code)
    except eryx.TimeoutError as exc:
        print(f"eryx: timeout: {exc}", file=sys.stderr)
        return 1
    except eryx.ResourceLimitError as exc:
        print(f"eryx: resource limit: {exc}", file=sys.stderr)
        return 1
    except eryx.ExecutionError as exc:
        print(f"{exc}", file=sys.stderr)
        return 1
    except (eryx.EryxError, OciError) as exc:
        print(f"eryx: {exc}", file=sys.stderr)
        return 1

    return 0


def _repl(args: argparse.Namespace, mcp_manager: object | None = None) -> int:
    """Run an interactive REPL using Session for persistent state."""
    if args.language != "python":
        # The REPL's line collection follows Python's block rules, so it would
        # split multi-line JavaScript or shell input; take code from -c, a
        # script or stdin instead.
        print(
            f"eryx: the REPL is Python-only; pass {args.language} code with -c, "
            "a script file or stdin",
            file=sys.stderr,
        )
        return 2
    kwargs: dict = {
        "resource_limits": make_resource_limits(args),
        "runtime_path": args.precompiled,
        "language": args.language,
    }
    net = make_net_config(args)
    if net is not None:
        kwargs["network"] = net
    if args.volume:
        kwargs["volumes"] = make_volumes(args)
    if mcp_manager is not None:
        kwargs["mcp"] = mcp_manager

    # Stream output in real-time
    kwargs["on_stdout"] = _write_stdout
    kwargs["on_stderr"] = _write_stderr

    try:
        session = eryx.Session(**kwargs)
    except eryx.EryxError as exc:
        print(f"eryx: {exc}", file=sys.stderr)
        return 1

    print(f"Eryx {eryx.__version__} (sandbox REPL)")
    print('Type "exit()" or Ctrl-D to quit.')

    buf: list[str] = []
    prompt = ">>> "

    while True:
        try:
            line = input(prompt)
        except (EOFError, KeyboardInterrupt):
            if buf:
                buf.clear()
                prompt = ">>> "
                print()
                continue
            print()
            break

        if not buf and line.strip() == "exit()":
            break

        buf.append(line)

        # Detect multi-line blocks: if the line ends with ':', or we're
        # already in a continuation and the line is indented / blank,
        # keep collecting.
        if line.rstrip().endswith(":") or (len(buf) > 1 and (line.startswith((" ", "\t")) or line.strip() == "")):
            prompt = "... "
            continue

        code = "\n".join(buf)
        buf.clear()
        prompt = ">>> "

        try:
            session.execute(code)
        except eryx.TimeoutError as exc:
            print(f"TimeoutError: {exc}", file=sys.stderr)
            continue
        except eryx.ResourceLimitError as exc:
            print(f"ResourceLimitError: {exc}", file=sys.stderr)
            continue
        except eryx.ExecutionError as exc:
            print(f"{exc}", file=sys.stderr)
            continue
        except eryx.EryxError as exc:
            print(f"EryxError: {exc}", file=sys.stderr)
            continue

    return 0


def _factory(argv: list[str]) -> int:
    """`eryx factory`: manage saved sandbox factories."""
    parser = argparse.ArgumentParser(
        prog="eryx factory",
        description="Manage sandbox factories saved with SandboxFactory.save().",
    )
    actions = parser.add_subparsers(dest="action", required=True)
    upgrade = actions.add_parser(
        "upgrade",
        help="rebuild a factory saved by another pyeryx version",
        description=(
            "Rebuild a factory saved by another pyeryx version, from the build "
            "inputs it stores, and save it to NEW. A saved factory only loads "
            "in the pyeryx version that saved it. OLD is left as it is, so "
            "processes still on the old version can keep using it."
        ),
    )
    upgrade.add_argument("old", metavar="OLD", help="factory file to rebuild")
    upgrade.add_argument("new", metavar="NEW", help="where to save the rebuilt factory")
    args = parser.parse_args(argv)

    if os.path.exists(args.new) and os.path.samefile(args.old, args.new):
        print("eryx factory upgrade: NEW must differ from OLD", file=sys.stderr)
        return 1
    try:
        factory = eryx.SandboxFactory.load(args.old, rebuild_if_incompatible=True)
        factory.save(args.new)
    except (eryx.EryxError, OSError) as exc:
        print(f"eryx factory upgrade: {exc}", file=sys.stderr)
        return 1
    print(f"Saved {args.new}")
    return 0


def main(argv: list[str] | None = None) -> int:
    raw_args = argv if argv is not None else sys.argv[1:]

    # Subcommand: eryx serve
    if raw_args and raw_args[0] == "serve":
        from eryx.serve import serve

        return serve(raw_args[1:])

    # Subcommand: eryx factory
    if raw_args and raw_args[0] == "factory":
        return _factory(raw_args[1:])

    parser = _build_parser()
    args = parser.parse_args(argv)
    if args.language is None:
        args.language = "shell" if args.shell_command else "python"
    elif args.shell_command and args.language != "shell":
        parser.error("--shell-command needs --language shell")

    # Create MCP manager if requested
    mcp_manager = make_mcp_manager(args)

    try:
        # -c CODE
        if args.command is not None:
            return _run_once(args.command, args, mcp_manager)

        # script file or stdin
        if args.script is not None:
            if args.script == "-":
                code = sys.stdin.read()
            else:
                try:
                    with open(args.script) as f:
                        code = f.read()
                except FileNotFoundError:
                    print(f"eryx: {args.script}: No such file", file=sys.stderr)
                    return 1
                except OSError as exc:
                    print(f"eryx: {args.script}: {exc}", file=sys.stderr)
                    return 1
            return _run_once(code, args, mcp_manager)

        # interactive REPL (only if stdin is a terminal)
        if sys.stdin.isatty():
            return _repl(args, mcp_manager)

        # piped input without '-' — read stdin anyway
        code = sys.stdin.read()
        if code.strip():
            return _run_once(code, args, mcp_manager)

        parser.print_help()
        return 0
    finally:
        if mcp_manager is not None:
            mcp_manager.close()


if __name__ == "__main__":
    sys.exit(main())
