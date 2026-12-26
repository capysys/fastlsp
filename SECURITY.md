# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| 0.7.x | Yes. Fixes are made on `main` and shipped in the next 0.7 release |
| 0.6.x | Security fixes only, until the binaries of 0.7.0 are published. End of life after that |
| < 0.6 | No |

`fastlsp --version` prints your version, and `fastlsp update` installs the latest release.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately with GitHub's [private vulnerability reporting](https://github.com/capysys/fastlsp/security/advisories/new) (**Security** → **Advisories** → **Report a vulnerability**). Only the maintainers can read the report. Include:

- Affected version, OS, and component (daemon, MCP server, CLI, or local dashboard)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and security impact

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Threat Model & Security Boundaries

[docs/SECURITY.md](docs/SECURITY.md) has the details, a test for every claim, and what is [not covered](docs/SECURITY.md#not-covered). In brief:

- **No programs from an untrusted repository:** Language servers and other tools inside a workspace only run after you have listed it in your own configuration, and nothing above the git root counts as part of it. A `fastlsp.toml` cannot name a command. See [Programs of the workspace](docs/SECURITY.md#programs-of-the-workspace).
- **No secrets for the daemon or language servers:** They get a short list of known variables, without tokens, keys, passwords or SSH variables. See [Environment](docs/SECURITY.md#environment).
- **Files stay inside the workspace:** Paths that leave it are rejected, including links, junctions and network paths, and files above 16 MiB are not read. See [Files](docs/SECURITY.md#files).
- **One channel per user:** A Unix socket or named pipe that only your user can open. See [Local IPC](docs/SECURITY.md#local-ipc).
- **Zero telemetry:** Only `update`, `doctor` and `ui` connect to a server, always GitHub, and `FASTLSP_NO_UPDATE_CHECK=1` turns off the daily check of the last two. The dashboard only listens on `127.0.0.1`. See [Network](docs/SECURITY.md#network).
- **Verifiable releases:** Archives carry a signed attestation of the workflow and tag that built them. See [Releases](docs/SECURITY.md#releases).

Language servers are not sandboxed. `rust-analyzer`, for example, runs build scripts and procedural macros, so open an untrusted Rust project with the same care as in an editor.
