# Protocol

The host serves one Windows session over HTTPS. A controller reaches it on three routes with one bearer token:
`/mcp` for the tools a model may call, `/connector/control` for the lease, and `/connector/files` to place and take
files, such
as a conversation's attachments. A model never sees the last two.

## Methods

`describe` lists them in `capabilities`.

| Method | MCP tool | What it does |
| --- | --- | --- |
| `describe` | `windows_describe` | The session's identity, who holds it, and what the host can do. Grants nothing |
| `control.resume` | none | Takes the lease for the described target. Joining a lease already held keeps it as it is |
| `control.heartbeat` | none | Renews the lease |
| `control.takeover` | none | Hands the session back to the human and stops what is running |
| `exec.run` | `windows_exec_run` | Runs one PowerShell command to its end and returns how it ended and what it printed |
| `files.put` | none | Places a file for the session's user, or makes the folder (see below) |
| `files.get` | none | Takes a file from the session's user's folder (see below) |
| none | `browser_*` | Relayed to Chrome DevTools MCP, when installed (see below) |

To add a tool: give `Toolset` a method for it, list it in `rust/host/src/mcp/catalog.rs` with its schema, and call
it from the handler in `rust/host/src/mcp/handler.rs`.

## Target and lease

`describe` returns a `target`: `hostInstance`, new each time a host starts, and `controlEpoch`. Every other call
names a target, and one naming another instance or epoch is refused with `stale_session`.

A host starts with the human owning the session. `control.resume` gives the controller a lease that lasts
5 seconds unless `control.heartbeat` renews it. The lease ends, and whatever is running is
stopped, when heartbeats stop, on `control.takeover`, or when the session is locked or disconnected; each of these
starts a new epoch, and `describe` reports why in `lastRevocation`. Nothing resumes by itself: the controller
describes the session again and resumes.

## Calls

A lease call is a POST to `/connector/control`:

```json
{"version": 1, "id": "any-id", "method": "control.heartbeat", "target": {"hostInstance": "h", "controlEpoch": 4}, "args": {}}
```

and answers `{"id", "result", "error"}`. A tool call is MCP `tools/call` on `/mcp` (Streamable HTTP, JSON
responses, protocol version 2026-07-28), with the target in `_meta["windows-tools/target"]`; a call without one is
made for the current target. There is no handshake: each request carries `MCP-Protocol-Version`, `Mcp-Method` and,
for a tool call, `Mcp-Name` headers, and its `_meta` names the protocol version and the client's capabilities. A
request missing them gets HTTP 400 and runs nothing. The same envelope comes back as
`structuredContent`, with `isError` set when `error` is.

An error carries `code`, `message` and `delivery`. `not_sent` means the call surely did not run. `unknown` means
it may have: nothing is replayed, so the caller looks at what happened before it tries again.

## exec.run

Arguments: `command` (PowerShell, up to 32,000 UTF-16 units) and `timeoutMs` (1,000 to 600,000, default 30,000).
Each command runs in a new Windows PowerShell process as the session's user, from the profile directory, inside a
job object. It is stopped with everything it started at the deadline, when the lease ends, or when the caller closes
the HTTP response. A command that ends on its own leaves running what it started, such as a program opened with
`Start-Process`; output such a program writes to the command's own console is read for at most a second more.

Result: `state` (`succeeded`, `failed`, `timed_out` or `cancelled`), `exitCode`, `durationMs`, `output` (stdout and
stderr in the order they arrived, the last 64 KiB), `outputTruncated`, and `error`: why the host could not run it,
with `exitCode` null, or null. The exit code is that of
`powershell -Command` for the same text, except that a program's own code is kept: non-zero only when the last
statement failed. One command runs at a time; a second waits for the first to end.

## Files

`PUT /connector/files?folder=<f>&name=<n>&hostInstance=<h>&controlEpoch=<e>` with the file's bytes as the body
(at most 32 MiB, else HTTP 413) places it as `%LOCALAPPDATA%\WindowsTools\files\<folder>\<name>`, in the user's
local app data, which by default only the user and administrators can read. A request missing a query field other
than `name` gets HTTP 400. Like a command, it runs only
under the lease for that target, one action at a time, and answers the lease call's envelope with `result`
`{"path", "written"}`. A file of that name already there is kept as it is (`written` false, the same `path`), so
what the user or an agent changed in it stays. The name appears only once the file is whole. The same request without
`name` and with an empty body makes the folder if it is missing, so the user can save in it before anything is placed,
and answers `{"path"}`, the folder's full path, or `folder_not_made`. A host that lists `files.get` takes this request;
an older one answers it HTTP 400.

`GET /connector/files?folder=<f>&name=<n>&hostInstance=<h>&controlEpoch=<e>` takes a file from that folder, under the
lease like a command. It answers HTTP 200 with the file's bytes, or HTTP 422 with the lease call's envelope saying why
not: `file_not_found`, `invalid_arguments` (a refused name, or a file over 32 MiB), `file_not_taken` (anything but a
regular file, such as a link or a folder) or a lease error such as `human_control`. Only a regular file is taken, never
through a link or junction.

`folder` is 1 to 64 letters, digits, `-` or `_`. A `name` is one file name, refused (`invalid_arguments`) rather than
renamed when Windows could read it another way: `.` or `..`, a character Windows forbids (`< > : " / \ | ? *` or a
control character, so no drive, path or alternate stream), a trailing dot or space, a device name (`CON`, `NUL`,
`COM1` and the like, with any extension), an invisible or direction character, or a full path over 259 characters.
A folder that is a link or junction is refused. Files stay until the user removes them.

## Browser tools

When installed, `tools/list` adds Chrome DevTools MCP's tools with `browser_` before each name, their schemas as the
server lists them. A call runs like `exec.run`: one action at a time, only under the lease, its target in `_meta`.
`result` is the server's own `tools/call` result (`content`, `isError`). A call the server refuses comes back
`invalid_arguments`, `not_sent`. A call stopped when the lease ends or the caller leaves (`cancelled`), after 60
seconds (`timed_out`), or whose server exits (`exited`) comes back `unknown`; the server and its Chrome are ended,
and the next call starts them again.

## Who is let in

One token of at least 32 characters, made by `--install` and sent as `Authorization: Bearer`. A request without it
gets 401 with an RFC 6750 challenge. A browser Origin other than the host's own is refused, and so is a request that
names another host than the address given to `--install`. A command has all of the user's access, so the token is the
key to the machine.

`--install <IPv4>` makes the token and a certificate for that address that signs itself, once, in
`%LOCALAPPDATA%\WindowsTools\state`, which only the user can read; a later run keeps them. It prints one line for the
controller, `https://<token>@<IPv4>:8767/<hex SHA-256 of the certificate>`, and the controller pins that fingerprint.
