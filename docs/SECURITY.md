# Security model

fastlsp runs a background process that starts language servers on behalf of agents and shells. It assumes that a repository you open may be hostile. To report a vulnerability, follow the [security policy](../SECURITY.md).

## Scope

Every claim on this page names the tests that prove it, and `tests/repository_policy.rs` fails if one of them is missing. Run a test yourself with `cargo test <name>`. A test marked with a system only runs there. CI runs all of them on Linux, macOS and Windows.

fastlsp decides which programs start, what they are given, which files it reads and who can talk to it. It does not sandbox a language server: once one runs, it can do whatever your account can. [Not covered](#not-covered) lists what follows from that.

## Programs of the workspace

A workspace is the directory of the project and everything around it up to the root of the git repository. Programs in it, such as `node_modules/.bin/vtsls` or `.venv/bin/basedpyright`, only run after you have listed it in [`trusted_workspaces`](CONFIGURATION.md#trusted-workspaces) of your own configuration.

| Claim | Proof |
| --- | --- |
| Language servers inside a workspace are ignored until you trust it, and an error names the one that was not run. | `servers_of_the_workspace_are_not_run`, `servers_of_a_workspace_are_ignored_until_the_user_trusts_it` |
| Nothing above the root of the git repository is ever considered part of the project, not even for a trusted one. Outside of git, that goes for everything above the project. | `servers_above_the_git_root_are_not_run`, `packages_find_tools_of_their_repository_but_not_beyond` |
| Entries of `PATH` that lead into an untrusted workspace are skipped, and so are relative ones. | `path_entries_in_the_workspace_are_not_searched` |
| The `cargo` that `check` runs is never one from an untrusted workspace. | `cargo_of_the_workspace_is_not_run` |
| A link in an untrusted workspace does not lead to a program elsewhere, and trust for a directory does not extend beyond it, neither with `..` nor through a link. | `links_of_the_workspace_do_not_lead_to_trusted_programs`, `trust_covers_whole_directories_of_the_workspace`, `trust_in_a_package_does_not_extend_to_its_repository` |
| If you only trust a package of a repository, servers do not use the TypeScript version or the Python environment of the rest. | `trust_in_a_package_does_not_cover_the_compiler_of_its_repository`, `trust_in_a_package_does_not_cover_the_python_of_its_repository` |
| `typescript-language-server` is told which TypeScript version to load, and not started if there is none but that of an untrusted workspace. | `typescript_language_server_never_searches_for_a_compiler_itself` |
| The Python interpreter that servers get instead is not a link into an untrusted workspace. Without any on your `PATH`, they get a path that nobody can create. | `interpreters_linked_from_the_workspace_are_not_used`, `nobody_can_provide_a_missing_interpreter` |
| A result that differs because the project's own TypeScript or Python environment was left out is `partial` and says so. | `results_without_the_tools_of_the_project_are_not_complete` |
| Trusted workspaces use their own tools. | `trusted_workspaces_use_their_own_tools` |

`vtsls` and `typescript-language-server` normally load the TypeScript version of the project, and BasedPyright starts the interpreter of its virtual environment. In an untrusted workspace, fastlsp tells them to use their own TypeScript version and the `python` in your `PATH`.

## Repository configuration

A `fastlsp.toml` inside a repository can select a server, but never introduce a command. Only your own configuration can allow one.

| Claim | Proof |
| --- | --- |
| `cmd`, `exec`, `shell` and `args` are rejected. | `rejects_shell_or_args_in_repo_config` |
| `preset` only accepts the built-in servers: `vtsls`, `typescript-language-server`, `basedpyright`, `pyright`, `rust-analyzer` and `gopls`. | `rejects_unknown_preset_in_repo_config` |
| `command` and `binary` only accept an absolute path that you have listed in `allowlisted_binaries` in your own configuration. | `rejects_arbitrary_command_in_repo_config`, `permits_binary_explicitly_allowlisted_in_global_config` |
| The path that you listed is the one that starts, even if the repository names a link to it. | `repositories_cannot_move_an_allowlisted_binary` |
| A workspace cannot stand in for your own configuration, not even if you have no home directory. | `workspaces_cannot_provide_the_configuration_of_the_user` |
| On Windows, a launcher written by npm is not executed: fastlsp reads the script path from it and starts Node.js without a shell. | `windows_npm_launcher_runs_without_a_shell` (Windows) |

## Environment

The daemon and all language servers get a short list of variables that programs need, such as `PATH`, `HOME`, `CARGO_HOME` and `GOPATH`, instead of everything in your shell. Name further ones in [`pass_env`](CONFIGURATION.md#environment-variables).

| Claim | Proof |
| --- | --- |
| Tokens, keys, passwords and SSH variables reach neither the daemon, a language server nor a compiler. | `daemon_does_not_inherit_secrets`, `servers_do_not_inherit_secrets`, `compilers_do_not_inherit_secrets` |
| A variable that fastlsp does not know is left out. So is a known one whose name contains `TOKEN`, `SECRET`, `PASSW`, `PASSPHRASE`, `CREDENTIAL`, `KEY`, `AUTH` or `SSH`, or whose value is a URL with a user name. | `only_known_variables_without_secrets_are_passed_on` |
| For language servers, a variable whose value is a path or a list of paths loses the absolute ones in an untrusted workspace, unless it names a directory of your user or the system, such as `HOME` and `TEMP`. | `code_is_only_loaded_from_trusted_directories`, `single_directories_and_programs_have_to_be_trusted_too` |
| `VIRTUAL_ENV`, `CONDA_PREFIX`, `PYTHONHOME`, `PYTHONUSERBASE`, `PYTHONPATH`, `NODE_PATH` and the library paths of Linux and macOS lose relative paths as well. | `code_is_only_loaded_from_trusted_directories` |
| The same goes for asking `rust-analyzer` for its version, which happens before it is used. | `libraries_of_the_workspace_are_not_loaded` |
| Variables about toolchains come from the process that calls fastlsp and only reach language servers for calls with the same values. No other call uses such a server. | `servers_get_the_environment_of_their_client`, `servers_get_the_variables_of_the_client_instead_of_the_own_ones` |
| Your own `pass_env` is the only exception. | `variables_named_by_the_user_are_passed_on` |
| On Windows, language servers are told not to look for programs in the current directory, which is the project (`NoDefaultCurrentDirectoryInExePath`). | `programs_are_not_searched_in_the_current_directory` (Windows) |

## Files

Each request names the workspace it belongs to, and fastlsp reads source files and project configuration only inside of it.

| Claim | Proof |
| --- | --- |
| The daemon rejects requests without an absolute workspace directory. | `requests_have_to_name_their_workspace` |
| A path that leaves the workspace is rejected by `check`, `impact`, `context`, `outline` and `hook`, whether with `..`, as an absolute path, or through a symbolic link or junction. | `links_out_of_the_workspace_are_rejected` |
| On Windows, fastlsp rejects network and device paths before it opens them. Opening one would already sign you in to a foreign server. This includes links that lead there, and paths that programs understand differently, such as `\\?\C:\link\..\a.ts`. | `network_and_device_paths_are_never_opened` (Windows), `network_and_device_paths_are_recognized_without_opening_them` (Windows) |
| The same goes for what a repository can name itself: a `.git` file or link, and the `binary` in `fastlsp.toml`. | `network_and_device_paths_are_never_opened` (Windows), `links_off_the_disk_are_no_git_directories` (Windows), `binaries_named_by_a_repository_are_not_opened` (Windows) |
| An open file is not read again after a link has replaced it or a directory above it. | `documents_replaced_by_links_are_not_read_again` |
| A workspace on a network share only reaches that share. | `workspaces_on_a_share_only_reach_that_share` (Windows) |
| Paths are compared exactly, so a similar name is not mistaken for the workspace. | `names_that_only_look_the_same_are_told_apart` |
| Results never quote source lines from outside the workspace, even if a language server names such a location. | `code_outside_of_the_workspace_is_not_quoted`, `files_outside_of_the_workspace_are_not_quoted` |
| `fastlsp.toml`, `tsconfig.json` and the like are not read through a link that leaves the workspace. | `configuration_linked_from_elsewhere_is_not_quoted`, `text_is_only_read_within_the_root` |
| Checks of a directory do not follow links out of the workspace. | `links_out_of_the_workspace_are_not_followed` |
| Files above 16 MiB are not read, whether source or configuration. | `oversized_files_are_not_read`, `oversized_configuration_is_not_read`, `files_are_read_up_to_the_limit` |
| Only regular files are read, no pipes or devices. | `only_regular_files_are_read` |

## Local IPC

The CLI and the MCP server talk to the daemon over a channel limited to your user.

| Claim | Proof |
| --- | --- |
| On Windows, it is a named pipe whose access list only contains your user. | `only_the_current_user_may_open_the_pipe` (Windows) |
| On Linux and macOS, it is a Unix socket with mode `0600` in a directory with mode `0700`. | `live_socket_is_never_replaced_and_stale_socket_is` (Linux, macOS), `other_users_have_no_access_to_the_socket_directory` (Linux, macOS) |
| A second daemon never takes over the socket of a running one. | `live_socket_is_never_replaced_and_stale_socket_is` (Linux, macOS) |
| A daemon left over from an older version is replaced, and an older client never replaces a newer daemon. | `handshake_detects_protocol_and_binary_version_skew`, `older_client_never_replaces_newer_daemon` |

## Isolation between clients

All shells, editors and agents of your user share one daemon, and calls for the same project share a language server.

| Claim | Proof |
| --- | --- |
| Two worktrees of a repository never see the diagnostics of each other, while four clients work on them at the same time. Each worktree has one language server for all clients. | `independent_clients_and_worktrees_do_not_affect_each_other` |
| Files of a linked worktree inside of the main checkout are neither reported to its language server nor part of its results. | `changes_in_a_nested_worktree_are_not_those_of_the_main_checkout`, `files_of_nested_worktrees_do_not_belong_to_the_workspace` |
| Calls only share a language server if they find the same language server and toolchain on their `PATH`. Clients of older versions, which get the variables of the daemon, never share one with newer ones. | `clients_only_share_a_server_with_the_same_toolchain`, `clients_that_send_no_environment_have_servers_of_their_own` |
| A client can only cancel its own requests. | `requests_are_only_cancelled_by_their_own_connection` |
| A client that goes away or cancels a call does not affect others, and leaves the language server with the right text. | `cancelled_start_is_taken_over_by_the_next_request`, `abandoned_requests_leave_documents_in_sync` |
| If a client stops the daemon, calls of others are answered by the next one, and not by a language server that is about to end. | `requests_survive_that_another_client_stops_the_daemon`, `unfinished_requests_are_not_answered_by_a_server_that_stops` |
| A client that gives up early does not end a language server that an older call still waits for, unless it is silent for half of the time a call may take. | `impatient_clients_do_not_end_servers_that_others_wait_for` |

## Network

fastlsp sends no telemetry. Only `update`, `doctor` and `ui` connect to a server, always GitHub, and use the `curl` of the system for it.

| Claim | Proof |
| --- | --- |
| No library for HTTP, TLS or the like is a dependency. CI also enforces this with `cargo deny`. | `no_network_library_is_a_dependency` |
| No code besides the updater runs `curl`, and none besides the dashboard uses sockets. | `only_update_and_dashboard_use_the_network` |
| Requests go to `capysys/fastlsp` on GitHub, only over HTTPS, and carry the version of fastlsp but nothing about you or your code. | `requests_go_to_the_repository_and_carry_only_the_version` |
| `doctor` and `ui` ask for the latest release at most once every 24 hours, and never with `FASTLSP_NO_UPDATE_CHECK=1`. | `passive_check_refreshes_once_per_day`, `opting_out_skips_network_cache_and_notice` |
| The dashboard only listens on `127.0.0.1`. | `ui_server_binds_strictly_to_loopback_and_serves_routes` |
| It rejects foreign `Host` headers and cross-site requests to reset the statistics. | `validates_loopback_hosts_origins_and_fetch_site` |
| Its page loads nothing from other hosts. | `dashboard_html_is_self_contained_and_carries_the_brand_mark` |

`fastlsp ui` runs until you stop it and has no authentication. While it runs, other programs on the machine can read the recorded statistics, including workspace paths, and reset them.

## Releases

| Claim | Proof |
| --- | --- |
| `fastlsp update` only installs an archive that matches its SHA-256 digest in the `SHA256SUMS.txt` of the release. | `verifies_archives_against_checksum_file` |
| The release workflow attests where each archive and `SHA256SUMS.txt` were built, and verifies that before it publishes them. The job that runs code of dependencies cannot publish. | `releases_are_attested_and_verified_before_they_are_published` |
| Workflows only use actions pinned to a commit. | `actions_are_pinned_to_commits` |
| CI checks all dependencies for known vulnerabilities in a job of its own, and accepts only exceptions with a documented reason. | `dependencies_are_audited_in_a_job_of_their_own` |

`SHA256SUMS.txt` comes from the same release as the archives. It detects a damaged or altered download, but not a release that somebody else published. The attestation does: it is signed for the workflow, repository and tag that built the file. `fastlsp update` does not check it. You can, with the [GitHub CLI](https://cli.github.com/):

```bash
gh attestation verify fastlsp-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz \
  --repo capysys/fastlsp \
  --signer-workflow capysys/fastlsp/.github/workflows/release.yml \
  --source-ref refs/tags/vX.Y.Z
```

For 0.7.2, this works for the archives. `SHA256SUMS.txt` is only attested in later releases.

## Data on disk

The [ledger](CONFIGURATION.md#files) records the tool, client name, workspace path, language, duration and byte counts of each call. Logs are written to rotating local files. They contain error messages and whatever a language server writes to its standard error, which may include paths, names and code. Neither leaves your machine.

| Claim | Proof |
| --- | --- |
| The ledger contains no source code, symbol names or results. | `statistics_contain_no_code` |

## Resource limits

| Claim | Proof |
| --- | --- |
| IPC and LSP messages are capped at 64 MiB. | `framing_round_trip_and_max_frame_rejection`, `content_length_frame_round_trip_and_size_cap` |
| At most 128 documents per language server stay open, 64 files with diagnostics outside the workspace and 8192 pending file changes are kept. | `least_recently_used_documents_make_room_for_new_ones`, `external_files_are_capped_without_losing_workspace_files`, `pending_changes_are_bounded_and_report_overflow` |
| At most six language servers stay warm (`FASTLSP_MAX_SERVERS`, up to 64), and idle ones are shut down. Those with requests in progress are kept until these end. | `max_servers_env_parsing_defaults_and_clamps`, `number_of_warm_servers_is_configurable`, `workspace_lru_evicts_idle_entries_after_ttl`, `servers_with_active_requests_are_not_evicted` |
| A language server that passes its memory limit, including its child processes, is stopped once it is unused. | `servers_that_need_too_much_memory_are_stopped` |
| If all language servers together pass three quarters of the physical memory (`FASTLSP_MAX_MEMORY_MB`), they are stopped until they do not, unused ones first. | `unused_servers_make_room_in_memory`, `requests_fail_if_their_server_needs_too_much_memory`, `max_memory_env_defaults_to_a_share_of_the_physical_memory` |
| Every request ends within its limit, 120 seconds by default (`FASTLSP_REQUEST_TIMEOUT_SECS`). | `requests_fail_within_their_limit`, `request_timeout_env_is_optional_and_clamped` |
| A language server that hangs or stops reading is replaced. | `hung_servers_are_replaced`, `hung_servers_are_replaced_for_impatient_clients`, `servers_that_stop_reading_are_replaced`, `servers_that_stop_reading_are_replaced_for_impatient_clients` |
| Work that nobody waits for anymore is cancelled in the language server. | `cancelled_calls_are_cancelled_in_the_language_server`, `requests_of_a_client_that_went_away_are_cancelled` |
| A compiler run goes on for at most ten minutes when nobody waits for it anymore, and ends with the daemon. | `stopped_daemon_ends_the_compiler` |
| If file changes are lost, the language server is replaced instead of answering for old files. Files in a directory that is moved away count as deleted. | `changes_are_never_lost_without_notice`, `files_in_directories_that_are_gone_are_deleted`, `deleted_files_do_not_hide_others_that_moved`, `files_in_new_directories_that_are_gone_again_are_deleted`, `files_that_are_gone_before_the_watcher_looks_are_deleted`, `directories_that_were_never_watched_are_unknown` |
| A language server and its child processes end together. | `servers_end_with_their_helpers_but_without_each_other` |
| On Windows and Linux, they end even if the daemon is killed. | `windows_servers_do_not_outlive_a_killed_daemon` (Windows), `linux_servers_do_not_outlive_a_killed_daemon` (Linux) |

## Not covered

- **What a language server or compiler does itself.** `rust-analyzer` and `cargo` run build scripts and procedural macros, and follow `.cargo/config.toml` and `rust-toolchain.toml`, in every workspace. `gopls` runs `go`. Servers may follow links, read files anywhere, and connect to the network, for example to download type definitions. fastlsp only limits which server starts, its environment and what of its answers is shown. Open an untrusted Rust or Go project with the same care as in an editor.
- **Programs that you installed yourself.** Whatever is on your `PATH` outside of the workspace is trusted. If you have put a link into a workspace there, as `npm link` does, fastlsp does not start it, but a language server could.
- **Paths within flags and commands.** `RUSTFLAGS` and the like are passed on as they are, and so are relative paths in variables that may hold something else, such as `RUSTC_WRAPPER`.
- **Memory between two measurements.** It is measured every five seconds.
- **Other programs of your user.** They can talk to the daemon, change its configuration, and exchange a file between a check and its use.
- **Hard links.** They cannot be told from ordinary files.
- **Network drives with a letter.** You connected them, so they count as local disks.
- **Linked git worktrees.** The `HEAD` file of the worktree is read where git keeps it, which is outside of the workspace, to notice a change of branch.
