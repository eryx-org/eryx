# Command-Line Interface

Eryx includes a CLI for running Python code in a sandbox directly from the terminal. It supports an interactive REPL, script execution, inline code, and stdin.

## Installation

The CLI is included with the Python package:

```bash
pip install pyeryx
```

Or run without installing using `uvx`:

```bash
uvx --with pyeryx eryx
```

## Usage Modes

### Interactive REPL

Start an interactive session with persistent state:

```bash
python -m eryx
```

```text
Eryx 0.3.1 (sandbox REPL)
Type "exit()" or Ctrl-D to quit.
>>> x = 42
>>> print(x * 2)
84
>>> exit()
```

The REPL uses a `Session` under the hood, so variables, functions, and classes persist between inputs. Multi-line blocks (functions, classes, loops) are detected automatically.

### Execute a Script File

```bash
python -m eryx script.py
```

### Execute Inline Code

```bash
python -m eryx -c 'print("Hello from the sandbox!")'
```

### Read from Stdin

```bash
echo 'print(1 + 1)' | python -m eryx -
```

Or pipe without the `-` flag:

```bash
echo 'import sys; print(sys.version)' | python -m eryx
```

## Flags

### Resource Limits

| Flag                 | Description                       | Default |
| -------------------- | --------------------------------- | ------- |
| `--timeout MS`       | Execution timeout in milliseconds | 30000   |
| `--max-memory BYTES` | Maximum memory in bytes           | 128MB   |

```bash
python -m eryx --timeout 5000 -c 'print("quick")'
python -m eryx --max-memory 67108864 script.py   # 64MB limit
```

### Runtime

| Flag                         | Description                                                    |
| ---------------------------- | -------------------------------------------------------------- |
| `-s`, `--precompiled PATH`   | Run in the precompiled Python runtime (`.cwasm`) at PATH instead of the built-in one |

Build one with packages baked in using [`eryx-precompile`](./precompile.md#bundling-packages), then run code in it.
Only use files you trust: a precompiled runtime is native code.

```bash
eryx-precompile compile -o numpy.cwasm \
  --preinit --stdlib ./python-stdlib \
  --package numpy-2.2.3-wasi.tar.gz --import numpy

python -m eryx --precompiled numpy.cwasm -c 'import numpy; print(numpy.array([1, 2, 3]).sum())'
```

### Shell Commands

| Flag                          | Description                                                                  |
| ----------------------------- | ---------------------------------------------------------------------------- |
| `--shell-command NAME=PATH`   | Give the shell the WASI command at PATH as NAME (repeatable, implies `-l shell`) |

PATH is a `.wasm` file (see [Building Commands](./building-commands.md)), or
`oci://HOST/REPO:TAG` (or `@sha256:<hex>`) to fetch one from a registry. The
CLI pulls anonymously, checks the layer's sha256, and caches the `.wasm` under
`~/.cache/eryx/oci/`; a registry that needs credentials isn't supported.
With `--net` or `--allow-host`, commands get that network policy, through the
sandbox's proxy.

```bash
pip install 'pyeryx[shell]'
python -m eryx --shell-command count=count.wasm -c 'printf "a b\n" | count'
python -m eryx --shell-command rg=oci://ghcr.io/eryx-org/commands/eryx/rg:15.1.0-r.2 \
  -v $(pwd):/src:ro -c 'cd /src && rg -n TODO'
python -m eryx --net --shell-command obscura=oci://ghcr.io/eryx-org/commands/eryx/obscura:0.2.8-r.1 \
  -c 'obscura fetch --dump text https://example.com'
```

### Networking

| Flag                   | Description                                                                 |
| ---------------------- | --------------------------------------------------------------------------- |
| `--net`                | Allow access to any public host                                             |
| `--allow-host PATTERN` | Allow access only to hosts matching pattern (repeatable, implies `--net`)   |

Either way, localhost and private networks stay blocked (the default `NetConfig` blocks).

```bash
python -m eryx --net -c 'import urllib.request; ...'
python -m eryx --allow-host '*.example.com' -c '...'
```

### Filesystem

| Flag              | Description                                  |
| ----------------- | -------------------------------------------- |
| `-v SRC:DST[:ro]` | Mount host directory SRC at sandbox path DST |

```bash
# Mount current directory read-write
python -m eryx -v $(pwd):/mnt/data script.py

# Mount read-only
python -m eryx -v /path/to/files:/input:ro -c 'print(open("/input/data.txt").read())'
```

### MCP (Model Context Protocol)

| Flag               | Description                                                            |
| ------------------ | ---------------------------------------------------------------------- |
| `--mcp`            | Enable MCP server integration (auto-discovers from user-wide IDE configs) |
| `--mcp-project`    | Also read MCP configs in the current directory (implies `--mcp`)          |
| `--mcp-config PATH`| Path to MCP config file (implies `--mcp`, can be repeated)               |

```bash
# Auto-discover MCP servers from user-wide Claude, Cursor, Zed, Windsurf, Codex, Gemini configs
python -m eryx --mcp -c 'r = await mcp["github"].search_repos(query="test"); print(r)'

# Also use .mcp.json, .vscode/mcp.json, ... in the current (trusted) directory
python -m eryx --mcp-project -c '...'

# Use a specific config file
python -m eryx --mcp-config .mcp.json -c '...'
```

See [MCP Integration](./mcp.md) for details on config discovery and supported IDEs.

### Other

| Flag           | Description            |
| -------------- | ---------------------- |
| `--version`    | Print version and exit |
| `-h`, `--help` | Show help message      |

## Subcommands

### `eryx serve`

Start an MCP server that exposes the sandbox as a `run_python` tool:

```bash
eryx serve                              # basic sandbox server
eryx serve --timeout 60000 --net        # with options
eryx serve --mcp                        # with inner MCP tools
```

The serve subcommand accepts all the same sandbox flags listed above. See [MCP Server](./mcp-server.md) for full documentation.

## Examples

```bash
# Quick one-liner
uvx --with pyeryx eryx -c 'import sys; print(f"Python {sys.version}")'

# Run a script with timeout
uvx --with pyeryx eryx --timeout 5000 script.py

# Network-enabled execution
uvx --with pyeryx eryx --allow-host 'httpbin.org' -c '
import urllib.request
resp = urllib.request.urlopen("https://httpbin.org/get")
print(resp.read().decode())
'

# Mount a local directory (read-only)
uvx --with pyeryx eryx -v ./data:/data:ro -c '
import os
print(os.listdir("/data"))
'
```

## Next Steps

- [Sandboxes](./sandboxes.md) — Sandbox configuration
- [MCP Integration](./mcp.md) — Connect to MCP tool servers
- [MCP Server](./mcp-server.md) — Expose the sandbox as an MCP tool
- [Resource Limits](./resource-limits.md) — Controlling execution constraints
- [VFS and File Persistence](./vfs.md) — Virtual filesystem and volume mounts
