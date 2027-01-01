# Changelog

All notable changes to this project will be documented in this file.

## [Unreleased]

### Added

### Changed

- Times are handled by `jiff` instead of `chrono`, which is unmaintained
  (RUSTSEC-2026-0543), and `rmcp` moves to 3.17 without its `chrono` feature, so
  `chrono` is no longer in the dependency tree. A pack's `created_at` is now
  written with `Z` instead of `+00:00`; both are RFC 3339 and older archives
  read as before.
- `since` of `git_log` also accepts ISO 8601 forms beyond RFC 3339, such as a
  time without seconds or an offset written `+0900`. A time without an offset is
  still refused.
- With the newer `rmcp`, the output schemas of the `pack_*` tools list as
  required every field the tools always write, and `prompts/list`, which lds
  never offered, answers "method not found" instead of an empty list.

### Deprecated

### Removed

### Fixed

### Security

## [0.25.1] - 2026-12-30

### Fixed

- **Each published crate now carries the README**, so crates.io shows one.

## [0.25.0] - 2026-11-28

### Added

- `lds pack verify <archive>` and the `pack_verify` MCP tool check an archive
  against its own digests, from the archive alone. Every archive now ends with
  a trailer (`pack.trailer.toml`, outside `payload/`) recording the SHA-256 of
  each packed file, the kind of every other entry and the hash of the manifest,
  and the zstd stream carries a frame checksum; verify reads the whole archive
  and reports truncation, corruption and content mismatch. An archive written
  before digests existed reports `unverifiable`, neither a pass nor a failure.
  `pack inspect` reads only the manifest and now says it does not check
  integrity. `PACK_FORMAT_VERSION` stays 2: older readers skip the trailer and
  ignore the new manifest `digest` key (#4)
- `lds pack create`, `restore`, `inspect` and `verify` take `--json`, which
  prints one JSON document with the same fields the MCP tools return, and
  `--exit-code`, which exits 3 when the run succeeded but has items needing
  attention (a secret that was not carried, a link that leaves the project, a
  path that vanished while packing, an archive that cannot be verified, ...).
  Every result now carries `needs_attention` and an `attention` list, each item
  tagged by `kind`. Without the flags nothing changes: text output, and exit 0
  for any run that succeeded. `inspect --exit-code` reads the whole archive so
  the trailer's items count; `inspect --json` says in `trailer` and
  `attention_complete` whether it did (#4)
- `lds pack create` reports files that changed while they were being packed.
  Each file is looked at when it is opened and again once it is read, and the
  trailer records what differed in `changed_during_pack` (also on `pack_create`
  and, once the trailer is read, `pack_inspect`): `shrank` (zero-filled),
  `grew` (the added bytes are left out), `modified` (its modification time
  moved), `replaced_since_scan` (another file was put at the path after the
  scan, as an editor's save does), `replaced` (the path names another file after
  the read) and `not_rechecked` (the second look itself failed, so nothing is
  known). The run is not failed and the archive still verifies; the item is in
  `attention`, except for a file whose only change is `replaced_since_scan`,
  which is recorded but needs nothing. A consistent snapshot of a live database
  remains the caller's job (#4)
- `lds pack create` takes repeatable `--secret-glob`, `--cache-dir`, `--keep`
  and `--no-link-report`, which add rules for that one run and root without
  touching `config.toml`. They combine with `[pack]` by the same rule
  (additions add, `keep` subtracts) and are recorded in the manifest's new
  `command_line_rules` key, also returned by `pack create --json`, `pack
  inspect --json` and the MCP results; the key is absent from the manifest when
  no flag was given. The MCP `pack_create` tool is unchanged (#4)
- `lds pack restore <archive> [PATHS]...` restores only what the paths select.
  Paths are globs relative to the project root (`*` stays within one path
  component, `**` crosses them) and a directory selects everything under it.
  `--dry-run` names the same entries the restore would write. A pattern that
  matches nothing the archive knows about is an error and nothing is written,
  the destination directory included; one that names only a secret the pack did
  not carry (or a cache or lost path it records) writes nothing for it and is
  reported in the usual lists and attention items. A partial restore wires no worktree: a worktree pointer
  file the selection reaches is left unwritten and listed in the result's new
  `pointers_not_restored` (and as a `pointer_not_restored` attention item);
  `would_remain` is empty and the other lists are limited to the selection. The
  result also gains `selection_patterns`, empty for a whole restore. The MCP
  `pack_restore` tool still restores the whole pack (#4)

### Changed

- `RestoreOptions` has a new public field `selection` (`Selection::All` from
  `RestoreOptions::new`), `RestoreReport` gains `selection_patterns` and
  `pointers_not_restored`, `Attention` gains `PointerNotRestored`, and
  `Operation::Restore` now carries the `Selection` it is for, so code that builds
  these with a struct literal or matches them exhaustively must be updated (#4)
- The `pack_create`, `pack_restore` and `pack_inspect` MCP tools now return
  structured content with an output schema, as `pack_verify` does, in place of
  a hand-written key list in the description. The text content is the same
  fields, now as compact JSON; each result gains `needs_attention` and
  `attention` (and `pack_inspect` also `digest`, `trailer` and
  `attention_complete`), and every existing key keeps its name and shape (#4)

### Deprecated

### Removed

### Fixed

- `pack create` writes the archive beside the output path and renames it into
  place only when the run succeeds. A failed run used to leave a partial
  archive at the output path, whose intact manifest made `inspect` report it
  as fine, and truncated any archive already there; now the output path holds
  either the previous archive or the complete new one (#4).
- `pack create`: a staging file (`.<name>.pack.XXXXXX.partial`) left behind by
  an interrupted run is no longer packed by the next run, and is recorded as
  skipped noise. A symlinked output path is written through instead of being
  replaced, and an existing archive's mode is kept when it is replaced. The
  archive is replaced by rename rather than rewritten in place, so a read-only
  archive is replaced, other hard links to it keep the old contents, and its
  owner is not carried over (#4).
- `pack create` no longer corrupts the archive when a file shrinks or grows
  while it is being read. The tar header took the file's size at open time and
  the body was copied until the file ended, so a file that changed in between
  left the two disagreeing and every following entry unreadable; the body is
  now exactly the size in the header — zero-filled if the file got shorter, cut
  if it got longer (#4).
- `pack create` no longer aborts on a socket, fifo or device in the project
  root. They were opened as if they were files, which failed on a socket and
  blocked forever on a fifo, so a directory holding a running program's state
  could not be packed at all. They are never opened now; each is recorded in the
  manifest's `skipped_special` with its kind and shown by `create` and
  `inspect`. Files are also opened without following links, one directory at a
  time from the project root, so a file or directory swapped for a link while
  the pack runs cannot pull in anything from outside the root; a path that
  vanished or changed into something else is listed in `dropped_during_pack`
  (#4).

### Security

## [0.24.1] - 2026-10-17

### Added

### Changed

### Deprecated

### Removed

### Fixed

- `git_commit` no longer fails with `pathspec '<path>' did not match any
  files` when the index holds a staged deletion (`git rm <path>`) and the
  commit stages paths one by one (a dotfile among the changes, or an explicit
  `paths` list naming the deleted path). The staged deletion is left in the
  index and included in the commit (#3).

### Security

## [0.24.0] - 2026-10-17

### Added

### Changed

- `rmcp` 1.8 → 3.5.1.
- examples: `lds-ops-pane` no longer shows the journal row or calls
  `journal_tail`; the pane and band read `session_info`, `git_worktree_list`
  and `publicity` only.

### Deprecated

### Removed

- The journal and outline modules (`lds-journal` / `lds-outline` crates, 44
  `journal_*` / `outline_*` tools and their `journal-mcp://` / `outline://`
  resources). Run the standalone journal / outline MCP servers instead, or
  reach them through an lds `[[route]]`.
- The `[remote.outline]` / `[remote.journal]` config sections and their env
  overrides (`LDS_OUTLINE_REMOTE_URL`, `LDS_JOURNAL_REMOTE_URL`,
  `LDS_JOURNAL_REMOTE_PROJECT_KEY`). A `config.toml` that still contains these
  tables keeps loading; they are ignored.

### Fixed

- The stdio server no longer exits when a client sends `server/discover`
  before `initialize` (#2).
- Cargo.lock: `chacha20` 0.10.1 → 0.10.2. The 0.10.1 release is yanked on
  crates.io (transitive via `rmcp` → `rand`); `cargo publish` warned on every
  crate that locks it.

### Security

## [0.23.0] - 2026-10-10

### Added

- examples: `examples/mods/lds-leak-guard` — a Claude Code mod (function hook
  on `tool.check` for `Bash`) that asks lds `publicity` before a Bash command
  writes to a remote (`git push` / `gh ... create` / `cargo publish` / ...):
  `deny` on a PUBLIC repository, `ask` otherwise, and `deny` for Bash
  `git commit` / `merge` / `worktree` / `branch -d` with a pointer to
  `mcp__lds__git_*`, so the session ownership guard is no longer bypassable
  from the shell. Requires Claude Code 2.1.287+. Validated with
  `claude plugin validate`, 17 tests under `claude plugin test`. Heredoc
  bodies (`python3 - <<'EOF' ... EOF`) are stripped before classification so
  a script that mentions `git push` is not read as the command itself, and
  the publicity lookup passes Claude's working directory as `root`.
- examples: `examples/mods/lds-ops-pane` — a mod whose `/lds` command opens a
  pane with the lds session root, per-platform publicity (`PUBLIC` in red),
  worktrees with session ownership, and the latest journal chapter, plus a
  one-line band above the prompt that repeats the publicity (`show_band`
  turns it off). Refreshes on `session.start` and every `turn.complete`;
  every lds call that fails is listed under `errors` instead of breaking the
  pane. Buttons carry hotkeys for keyboard-only terminals (SSH, tmux): after
  `ctrl+x tab` focuses the band or pane, `h` hides the band, `r` refreshes,
  `b` toggles the band. 15 tests under `claude plugin test`.

- publicity: optional `root` argument (absolute path to an existing
  directory) classifies that repository instead of the session root, and the
  result now carries `root`. A caller whose working directory differs from
  the lds session (the `lds-leak-guard` mod after `cd other-repo && git push`)
  can ask about the repository the command will touch. Relative or missing
  paths are rejected with `invalid_params`.
- `.claude-plugin/marketplace.json`: the repository is a Claude Code plugin
  marketplace listing the mods under `examples/mods/`, so
  `/plugin install lds-leak-guard --marketplace ynishi/local-develop-server`
  works in one step.

## [0.22.0] - 2026-08-26

### Changed

- journal: bump `journal-mcp-rmcp` 0.8.0 → 0.9.0 — the projection now shows
  what the EventLog holds. Every append to a section survives rendering
  (previously only the last one), sections outside the schema render instead
  of being dropped, untouched sections emit no heading, and bodies are escaped
  so a line starting with `#` no longer splits a chapter when the projection
  is read back. Chapter headers carry the written name, a rejected open leaves
  no orphan event, a duplicate chapter id returns a typed error, an empty body
  for a non-empty-required section is rejected at append time, and
  `journal_import_events` reports `schemas_unknown`. Existing stores migrate in
  place — no re-import needed.

### Deprecated

### Removed

### Fixed

### Security

## [0.21.0] - 2026-08-26

### Added

- journal: `journal_transfer` — moves history between the session-local
  EventLog and the `[remote.journal]` daemon **inside lds**, so the payload
  never passes through the caller. The export/import round-trip only works
  while the payload fits in a tool result, and real history does not: one
  markdown migration collapses an entire `journal.md` into a single `import`
  event that no chapter- or event-level chunking can split. Both directions
  are supported; each side is addressed by its own optional
  `from_project_root` / `to_project_root` (filesystem path for `local`,
  daemon namespace for `remote`), defaulting to the session root and the
  resolved `project_key`. Import stays atomic (a same-id/different-content
  event rolls the whole batch back; re-running is safe). `dry_run` reports
  chapter-level counts against the destination's chapter list and leaves the
  event counts null — event-level conflicts are only decided inside the
  destination's import transaction.

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.20.0] - 2026-08-26

### Changed

- journal: `journal_info` now returns a layered diagnostic —
  `mode` / `session` (this session's actual target: session_root, mount,
  resolved project_key, live remote chapter count) / `config` (provenance
  labels for the `[remote.journal]` url / token / project_key resolution,
  values never echoed) / `server` (daemon payload verbatim under `info`;
  its `project_root` is the daemon's startup-default store, which the old
  flat passthrough made read as "every call lands in default"). Embed mode
  is wrapped in the same shape for consistency.

## [0.19.0] - 2026-08-26

### Added

- journal: per-call `source: "local" | "remote"` override on the migration
  pair (`journal_export_events` / `journal_import_events`). Omitted, every
  call keeps going to the config-selected backend; `source="local"` in
  remote mode reaches the session-local EventLog through a lazily-built
  embed server, so a local→remote history migration is two tool calls with
  zero restarts. `source` on any other journal tool is rejected loudly;
  `source="remote"` without a `[remote.journal]` endpoint errors.

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.18.0] - 2026-08-26

### Added

### Changed

- journal: bump `journal-mcp-rmcp` 0.7.0 → 0.8.0 — the events-native migration
  pair (`journal_export_events` / `journal_import_events`, tool count 18 → 20)
  is now exposed in local mode too; remote mode already forwards them by the
  `journal_` prefix (no wrapper change needed).

### Deprecated

### Removed

### Fixed

### Security

## [0.17.0] - 2026-08-25

### Added

- `journal_dump` tool now forwarded through the journal module: renders the
  EventLog to a journal.md-equivalent Markdown string returned as the tool
  result (no server-side file write) — the client materializes the local
  file itself.
- journal module remote mode: `[remote.journal]` endpoint (url / token_env /
  project_key in `~/.config/lds/config.toml` or `<session_root>/config.toml`,
  env overrides `LDS_JOURNAL_REMOTE_URL` / `LDS_JOURNAL_REMOTE_PROJECT_KEY`,
  token default env `JOURNAL_MCP_HTTP_TOKEN`) forwards `journal_*` calls to a
  `journal-mcp --mcp-http` daemon over streamable HTTP (bearer auth,
  rustls). Calls that omit `project_root` get a project key injected so the
  daemon addresses this project's EventLog (one daemon, N EventLogs). The
  key is derived automatically as `<project_key_prefix>/<repo-name>`
  (prefix default `/data/journal`), so **one user-global `[remote.journal]`
  entry forwards every project** with per-repo namespacing; an explicit
  `project_key` pins a single project instead. Embed mode stays the default
  and an unreachable daemon fails loudly instead of falling back to a local
  EventLog. Remote mode mounts eagerly at server startup (keyed off the
  startup cwd) so the journal tools appear in a host's connect-time
  `tools/list`; embed mode stays session-gated to avoid creating
  `workspace/.journal.db` under an arbitrary launch cwd. Token resolution
  falls back from the `token_env` variable to a `token_file`
  (default `~/.config/lds/journal-mcp-token`) — MCP hosts spawn lds with an
  environment the user does not control per-project, so the server reads
  the token itself.

### Changed

- journal module: `journal-mcp-rmcp` 0.6.0 -> 0.7.0 (18 tools; upstream adds
  `journal_dump` and the streamable-HTTP daemon mode the remote forward
  targets).

### Deprecated

### Removed

### Fixed

### Security

## [0.16.1] - 2026-08-25

### Fixed

- **`[remote.outline]` can now point at an `https://` endpoint.** 0.16.0
  introduced remote mode against a daemon reached over a loopback port or a
  private network, and `crates/outline/Cargo.toml` declared `reqwest` with
  `default-features = false` and no TLS feature — which builds fine and fails
  only at connect time, on the first outline tool call, with
  `hyper_util::client::legacy::Error(Connect, ConnectError("invalid URL, scheme
  is not http"))`. Nothing in the config path rejects an `https` URL, so the
  endpoint reads as accepted: `session_start` logs `outline module in remote
  mode` with the URL, and the failure only surfaces once `list_tools` is
  forwarded — at which point `outline_*` simply does not appear in the caller's
  tool list. Hosting the SSOT behind a TLS-terminating provider is the ordinary
  case for a daemon that is not on the same machine, so `reqwest`'s `rustls`
  feature (what its own `default-tls` resolves to on 0.13) is now enabled.

## [0.16.0] - 2026-08-14

### Added

- **`[remote.outline]` — remote mode for the outline module.** Declared in the
  same `config.toml` as `[recipes]` / `[pack]` (user-global, overridden
  field-wise by the project-local file, overridden by `LDS_OUTLINE_REMOTE_URL`
  for one-off switches), it switches `outline_*` from the in-process embed over
  a local shelf to a streamable-HTTP client against a central
  `outline-mcp --mcp-http` daemon — one single-writer process owning the books
  for every device. The bearer token never lives in the file: `token_env` names
  the environment variable that carries it (default `OUTLINE_MCP_HTTP_TOKEN`).
  The connection is established lazily on the first outline call and a failed
  attempt is not cached, so a daemon that comes up later heals on the next
  call; an unreachable daemon fails that call loudly instead of silently
  falling back to the local shelf — two writable copies is the split this mode
  exists to remove. rmcp moves to 1.8 for the
  `transport-streamable-http-client-reqwest` transport.

## [0.15.0] - 2026-08-12

### Added

- **`[pack] no_link_report`** — names paths whose symlinks are packed without
  being reported. A link is reported because it is a problem: it breaks when the
  project lands on another machine. The exception is a directory that is *meant*
  to be links — a `.zsh/` tree shared across an operator's machines — where the
  operator already knows, and the entries only bury the links that do need
  attention. Joins `secret_globs` / `cache_dirs` / `keep` as operator-declared
  classification, and unlike them ships **no built-in default**: only the
  operator knows which of their directories are links by design.

  The reports exist to be acted on and scripted against, so nothing about this
  option shortens or summarizes them. `symlinks` stays complete and one record
  per link — redirect it to a file and process it. What a rule suppressed is
  simply absent, and every rule that suppressed something is named in
  `no_link_report_applied`, so an empty list is never ambiguous between "no
  links here" and "links hidden here". A rule that matched nothing is not
  listed: the manifest records what the scan did, not what the config said.

- **`kept_over_secret` in the manifest** — names every file a `keep` glob
  carried past a secret rule, with both globs.

  `keep` is the only subtractive list, and the only way a file the secret rules
  named ends up inside the archive. Until now it did so with no trace: `keep`
  short-circuited the secret check, so a rescued file was indistinguishable from
  one no rule ever matched. That is a legitimate thing to ask for —
  `.env.example` matches `.env.*` and holds placeholders — but it is also how a
  real credential gets carried by accident, when a glob written for one file
  turns out to match another. The override still applies; it is no longer
  silent.

  `PackRules::secret_reason` is replaced by `PackRules::classify`, returning a
  three-case `FileVerdict` (`Ordinary` / `Secret` / `KeptOverSecret`) so the
  rescued case cannot collapse back into "nothing matched".

- **`skipped_noise` in the manifest** — `.DS_Store` and `Thumbs.db` were dropped
  in silence; the constant naming them said so in as many words. Nothing about
  them needs acting on, which is exactly why they went unrecorded, but "dropped
  without a trace" is not a property worth having anywhere in this format. A
  path that is in the source tree and absent from the payload can now always be
  accounted for by one of `skipped_secret` / `skipped_cache` / `skipped_noise`.

- **`lds://docs/pack` MCP resource** — what a pack carries, what it
  deliberately leaves behind, and what restore repairs, as `text/markdown`
  alongside `lds://docs/multi-session` and `lds://docs/routing`. `pack` shipped
  in 0.14.0 with its behaviour explained only in tool descriptions and the
  README, so the two other subsystems had a doc resource and it did not. The
  doc covers the parts a caller has to act on rather than restating the tool
  schema: why `.git` is copied wholesale instead of bundled, why the scan
  ignores `.gitignore`, that `force` overwrites without wiping, the two
  worktree layouts and why a worktree beside the project needs both packs, and
  a table of the report fields worth branching on.

  Backed by tests that every listed doc resource actually resolves — a doc
  offered in `list_resources` but missing from `read_lds_resource` appears in a
  client's list and then fails to open, which is worse than not offering it.

- **`conflicting_worktrees` on the restore report** — worktree pairings left
  unwired because the counterpart's place is occupied by something that is not
  this worktree's other half. Nothing is written for these, and the field joins
  `needs_attention`. See the wiring entry under Security.

- **`hard_links_not_created` on the restore report** — hard link entries are
  reported instead of created, each with the `ln` command that would create it.

  A hard link is a second name for a file that already exists, and the archive
  says which one. That target is not in the pack: it names whatever sits at that
  path on the machine doing the restore. Creating the link would publish that
  file into the restored tree under a name the archive chose, and nothing this
  crate writes produces one to begin with — the scan stores every file as its
  own regular entry, so two names for one inode come back as two files.

  Skipping it quietly was not an option either: the restored tree would be
  missing a path the archive listed, with nothing to say why. So the link is
  named, the target is shown as the archive wrote it, and the command to create
  it is there to run once the operator has looked at what the target is. The
  field joins `needs_attention`, and a dry run lists the same links rather than
  counting them as entries that are going to appear.

  The command is runnable from anywhere. A target naming another entry in the
  same pack — what a tar writer produces for a project that genuinely contains
  hard links — is archive-relative, so it is resolved to where that entry
  landed; `ln 'payload/b.txt' …` would otherwise aim at whatever the operator's
  working directory happened to hold, which is also what `tar` itself would have
  done with it.

### Changed

- **`lds-pack` no longer treats any directory name as special.** `.claude/` was
  hard-coded as its own layer — a `CLAUDE_DIR` constant, a dedicated
  `ClaudeInfo` type in the manifest, a `claude` field in the `pack_create` /
  `pack_inspect` payloads, `missing_claude_link_roots` on `RestoreReport`, and
  a line of CLI output — all so that one directory's symlinks would be counted
  rather than listed.

  Nothing about that behaviour is a property of `.claude`. The condition it
  actually encoded was "the operator expects links here and does not want them
  reported", which is true of `.claude/` only under a profile-managed deployment
  and false of the ordinary case where it holds real files. Meanwhile the links
  under it were replaced by a count and a list of shared roots — a summary of
  the kind that cannot be scripted against and quietly drops the per-link
  `outside_root` flag, which is the part worth acting on. A vendor's name was
  baked into a published crate's types, manifest schema, CLI output and MCP tool
  contracts to encode an observation about one machine.

  Suppression is now declared with `no_link_report` (above) and nothing is
  summarized at all. `ClaudeInfo` and `Manifest.claude` are gone, replaced by
  `Manifest.no_link_report_applied` (the rules that fired, not a digest of what
  they hid); `RestoreReport.missing_claude_link_roots` becomes
  `link_reports_suppressed`, which reports the same rules on the restore side so
  an empty `dangling_symlinks` is not misread as "every link here is fine" when
  it means "every link I was shown is fine". It does not set `needs_attention`:
  the author declared those links expected, so there is nothing to do. The
  `claude` key is gone from both MCP payloads.

  This also deletes `summarize_link_roots` and with it three ways the old path
  lost information without saying so: a silent `MAX_ROOTS = 10` truncation, link
  targets that are relative dropped from the root computation entirely, and the
  `outside_root` flag lost for every summarized link.

  Breaking for anyone who read those fields in 0.14.0. There is no per-link
  successor to the summary, by design — the links are either reported in full or
  declared expected and left out.

- **`[pack]` globs can be scoped to a path.** A glob containing `/`
  (`docs/samples/*.pem`, `frontend/dist`) is now matched against the path
  relative to the project root; one without (`*.pem`, `.env`) still matches the
  file name at any depth. This is the convention `.gitignore` already
  established, so it is not a second one to learn, and every built-in is a bare
  name, so all of them keep reaching the whole tree exactly as before.

  Matching on the name alone left the operator's own rules with no way to say
  *where*. Reaching the whole tree is right when naming a kind of file and is
  the hazard when naming one particular file: `keep = ["*.pem"]`, written to
  carry one sample key, carries every private key in the project — and `keep` is
  the one list that can put a secret-matching file into the archive.
  `cache_dirs = ["dist"]` has the same shape, dropping any hand-written `dist/`
  that happens to share the name with a build output.

  `cache_dirs` entries are now compiled as globs rather than compared as literal
  directory names, so `frontend/dist` and `*.cache` both work. `PackRules`
  methods take the path alongside the name: `classify(name, rel)`,
  `is_cache_dir(name, rel)`, `no_link_report_match(name, rel)`.

- **A dropped cache now reports the size of what it dropped.**
  `Manifest.skipped_cache` moves from `SkipRecord` to a new `CacheRecord`
  carrying `file_count` and `total_bytes`.

  One record standing in for a whole subtree is the right granularity for
  something regenerable — nobody acts on the individual files inside `target/`.
  But it also meant a `cache_dirs` entry aimed at the wrong directory erased a
  tree of hand-written source behind a single line reading `dist`, which is
  indistinguishable from the line a correct rule produces. The figures are what
  make the record checkable: `dist → 412 files, 2.1 MB` does not look like
  `target → 38104 files, 4.2 GB`.

  Measuring costs one stat per file in a tree that is being pruned anyway, and
  no reads. Entries that cannot be read contribute nothing rather than failing
  the pack — the number is there to be eyeballed, and a cache is regenerable, so
  aborting over a permission error inside one would trade a real capability for
  a rounding error.

- **Credentials inside a dropped cache are now named.** `CacheRecord.secrets`
  lists any file below the cache that matched a secret rule.

  Pruning happens before the classification pass, so a `node_modules/.npmrc` was
  neither packed nor reported. Safe — nothing leaked — but the operator never
  learned a token was sitting there, and "safe because nobody looked" is the
  same shape as the other silent paths this release removed. The scan rides
  along on the walk that already measures the tree, so it costs nothing extra.
  Files a `keep` rule already calls safe are not re-flagged. Nothing about what
  travels changes: these are dropped with the rest of the cache either way.

- **Pack format version 1 → 2.** The manifest change above is the first that an
  older reader cannot interpret: 0.14.0 declares `claude` as a required field,
  so handed a manifest without one it fails on a missing key rather than saying
  what is actually wrong. Version 2 makes 0.14.0 refuse the archive with its
  "pack format is newer than this build supports" error instead, which is the
  message the version field exists to produce.

  This release still reads version 1 packs. Their `[claude]` section is ignored,
  so they restore with no summary and an empty `missing_link_roots` — the link
  roots such a pack recorded are not carried over into the new shape.

- **An archive entry's type decides what happens to it, in one exhaustive
  match.** `tar`'s own default for a type it does not recognize is to write it
  out as a regular file, which turns "I do not know what this is" into a write.
  Directories, regular files and symlinks are what this crate's writer produces
  and what restore extracts; hard links are reported (above); device nodes,
  fifos, sparse files, stray extension headers and anything unrecognized refuse
  the archive.

### Deprecated

### Removed

### Fixed

- **`pack_restore` now rewrites the wiring of worktrees that live *beside* the
  project, not only those inside it.** `pack_restore`'s contract is that it
  repairs each registered worktree's absolute gitdir wiring for the new
  location. It only ever did so for worktrees inside the packed root
  (`.worktrees/<name>`), which travel in the same pack. The layout `git
  worktree add ../name` produces — a sibling directory — was recorded as
  `included: false` and then skipped outright: `rewritten_worktrees` came back
  empty, and both halves stayed aimed at the machine the pack came from, which
  is precisely the state the tool documents itself as preventing. Restoring
  such a project left the repository and every one of its worktrees mutually
  unreachable, with nothing in the report saying so.

  A sibling worktree's two halves live in two different packs, so neither pack
  can complete the wiring alone. Restore now looks for the counterpart at the
  same offset from the new root that it had from the old one, which is where
  restoring a set of sibling projects puts it, and wires the pair up as soon as
  both are present. Order does not matter — whichever pack lands second
  completes it — and re-restoring with `force` repairs a pair that was left
  half-attached. A counterpart that is genuinely not on this machine is still
  reported rather than guessed at.

  This needed the pack of a worktree checkout to know which repository it
  belongs to: such a root has no `.git/worktrees/` of its own, only a `.git`
  *file* naming an absolute path on the source machine. The manifest gained
  `worktree_of` (name, admin path, repository root) to carry it. The field is
  optional and packs written before it read back as `None`, so the format
  version is unchanged.

  `RestoreReport` gained `missing_worktree_parent`, set when the restored pack
  is a worktree checkout whose repository is not beside it — the one case where
  the restored tree has no repository at all, and previously the report's
  quietest failure. `missing_worktrees` now means "the checkout is not on this
  machine" rather than "the checkout was outside the packed root", so a
  worktree sitting right where it belongs is no longer reported as missing.

- **`list_payload_paths` and the dry run refuse what a restore refuses.** A
  prediction that described an operation destined to abort was worse than no
  prediction, since the point of `dry_run` is to answer "what will happen"
  before anything is written.

- **A dry run and the restore it predicts now agree on where the destination
  is.** A restore creates the directory and canonicalizes it; a dry run must not
  create anything, so it canonicalized a directory that was not there, failed,
  and kept the path as the caller typed it. A relative destination, or one under
  a symlinked parent, therefore put the prediction's idea of "beside the root"
  somewhere the restore would never look — and worktree wiring is decided
  entirely by what sits beside the root, so the forecast was about a different
  operation than the one that would run.

  Both now resolve as far as the filesystem allows and no further: the nearest
  existing ancestor is canonicalized and the missing tail re-attached. Those
  components can only become real directories, never symlinks, so it is the same
  path a restore arrives at — reached without creating anything.

### Security

- **A restore no longer trusts an archive that arrived from elsewhere.** A pack
  is normally written by this crate, but an archive is untrusted input the
  moment it comes from somewhere else, and restore took it at its word in three
  places.

  An entry naming a path outside the destination (`..`, or an absolute
  component) was skipped and extraction carried on through the rest of an
  archive it had just found untrustworthy; it now refuses the whole archive with
  `EscapingArchivePath`. The same escape routed indirectly — one entry plants a
  symlink, a later one names a path through it, and the write lands wherever the
  link points — refuses with `WriteThroughSymlink`. The scan never descends into
  a symlinked directory, so a legitimate pack has no entries underneath one.

  The manifest travelling in the same archive was left unchecked, and restore
  joins its paths onto the destination too. A `worktrees[].path` of
  `/opt/other-project` was enough: `Path::join` discards its left side when
  handed an absolute path, so the worktree wiring would write `gitdir: …` over
  that project's `.git` file, aiming it at an admin directory of the archive's
  choosing. Entry names and manifest fields are the same kind of claim and are
  now checked by the same rule, before the payload is touched — a crafted
  archive is refused with the destination still empty. The check is not one a
  caller can forget: an archive-supplied path becomes a `Contained` or it
  becomes an error, and `Contained` is the only thing the wiring code is handed.
  The three worktree layouts likewise resolve through one named enum that both
  callers match exhaustively, so a layout added later cannot reach the write
  step without a case written for it.

- **Worktree wiring no longer treats occupancy of a path as proof of identity.**
  A counterpart path holding a `.git` *directory* was already protected as an
  independent repository, but a `.git` *file* was wired unconditionally: a
  same-named worktree belonging to a different repository had its pointer
  overwritten to name this pack's admin directory, hijacking that repository's
  worktree — and restore reported it as `rewritten`. The counterpart is now
  verified before either pointer is written, and anything that cannot be
  confirmed as this worktree's other half is left untouched and surfaced in
  `conflicting_worktrees` rather than in `missing_worktrees`, which would have
  advised restoring a pack on top of the occupant. The mirror case — this pack
  is a worktree and the repository beside it holds a foreign same-named worktree
  — is checked the same way.

- **The manifest is read up to a limit rather than to whatever the archive
  declares.** Reading happens before the archive has been judged, so how much
  memory that takes cannot be the archive's decision. Compression makes the gap
  enormous — a few megabytes of filler expand into gigabytes — and `inspect` is
  the first thing every restore, dry run and listing calls, so one small crafted
  file could end the process hosting them. Manifests above 64 MiB now refuse the
  archive with `ManifestTooLarge`; a real project's manifest records what was
  left behind rather than every file, and does not come close.

## [0.14.0] - 2026-08-11

### Added

- **`lds pack` — whole-project portability (`lds-pack` crate, `pack_*` MCP
  tools, and three CLI subcommands)** — new crate `crates/pack`, MCP tools
  `pack_create` / `pack_restore` / `pack_inspect`, and `lds pack create|restore|inspect`,
  which bundle a project *as it exists on the machine* into a single
  zstd-compressed archive and put it back somewhere else.

  The `.git` directory is copied wholesale rather than converted to a
  `git bundle`. A bundle is assembled from an enumerated set of refs, so
  everything outside that set — stashes, the reflog, local-only branches,
  objects no ref points at — is quietly left behind; copying the directory
  means there is no set to enumerate and nothing to forget. Verified against
  this repository: after a round trip `git fsck` still reports the dangling
  commit the source had, all five local-only branches survive, `git reflog`
  is intact, and `git status` still shows the uncommitted work in progress.

  Alongside git, the pack carries the untracked local state that ordinarily
  never leaves the machine — `workspace/` (including `.journal.db`),
  `.mcp.json`, `.ryo`, `.sandbox-snapshots` — and rewrites both halves of each
  registered worktree's absolute `gitdir` wiring so worktrees still resolve
  after landing at a new path.

  Three classes are handled deliberately rather than blindly:

  | class | treatment |
  |---|---|
  | secrets (`.env`, `*.pem`, `id_rsa`, …) | **not packed**, reported — moving credentials stays the operator's own business |
  | caches (`target/`, `node_modules/`, …) | **not packed**, recorded — regenerable by definition |
  | symlinks | packed as links, never followed; recorded so a restore elsewhere can name what dangles |

  `.claude/` is its own layer: packed verbatim, with its links counted and
  their shared root summarized rather than enumerated (a profile-managed
  setup commonly has 150+ of them, and a per-file list would bury the rest of
  the manifest). User-global state outside the project root is not collected.

  Every pack opens with a `pack.toml` manifest, so `lds pack inspect` answers
  "what is in here, and what did it leave behind?" without decompressing the
  payload.

  **Secret and cache classification is configurable, and `--dry-run` shows the
  result before anything is written.** The built-in secret list was also
  widened well past `.env` — `secret*.toml` / `secrets.*` / `credentials.toml`
  / `terraform.tfvars` / `*.auto.tfvars` / `service-account*.json` /
  `kubeconfig` / `.pgpass` / `.pypirc` / `.htpasswd` / `.dockercfg` / `*.p8` /
  `*.ppk` / `*.asc` / `*.gpg` are now recognized. That list can never be
  complete, though, so `~/.config/lds/config.toml` gained a `[pack]` section:

  ```toml
  [pack]
  secret_globs = ["my-app-keys.json", "*.vault"]
  cache_dirs   = ["dist"]
  keep         = [".npmrc"]
  ```

  `secret_globs` and `cache_dirs` **add to** the built-ins rather than
  replacing them, so declaring one project-specific name cannot silently
  disable the rest of the protection; `keep` is the sole subtractive list, for
  when a built-in rule is wrong for a given project. A malformed glob fails
  loudly and names itself rather than silently matching nothing.

  `lds pack create --dry-run` classifies and reports without writing an
  archive, which is what makes a configuration change checkable: edit `[pack]`,
  re-run the dry run, read what moved between "packed" and "not packed".

  `lds pack restore --dry-run` answers the other half — not *what would
  travel* but *what would happen here*: how many existing files would be
  replaced, which ones the pack does not carry and would therefore survive the
  restore, which symlinks would land dangling on this machine, and which
  worktree pointers would be rewritten. An existing destination is not an error
  during a preview (reporting the collision is the point), so `--force` is not
  needed to look. The "would remain" list is the concrete form of the overwrite
  semantics above: every path in it is still there afterwards.

  Predicting a dangling symlink before the link exists needs the payload, not
  just the filesystem — a relative link whose target is supplied by the pack
  itself resolves fine once both land, and checking the disk alone would report
  every such link as broken.

  `restore` refuses an existing destination unless `--force`, and `--force`
  overwrites rather than wipes: files already in the destination that the pack
  does not carry survive. Restoring a backup over a damaged working copy thus
  recovers everything the pack holds without deleting anything it never knew
  about, at the cost of leaving unrelated leftovers behind. The destination
  path itself is unconstrained — deeply nested, space-containing, non-ASCII,
  and relative destinations were all exercised, as was re-packing a restored
  copy and restoring that, with worktree pointers rewritten correctly in every
  case.

  Exposed as **MCP tools** (`pack_create` / `pack_restore` / `pack_inspect`)
  as well as CLI subcommands. lds exists to be driven by coding agents, so the
  MCP surface is the primary one and the CLI is the convenience. The handlers
  hand their work to `spawn_blocking`, since packing a whole project is
  synchronous, filesystem-bound and unbounded in size — the same reasoning that
  moved libgit2 off the async workers in 0.13.2. `pack_create.root` defaults to
  the active session root, while `out` and `into` are required rather than
  inherited from a working directory, so a caller always names where bytes land.

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.13.3] - 2026-08-01

### Added

- **Stash transaction management (`git_stash_*` MCP tools + `git_reset`
  guard)** — new sub-module `crates/git/src/stash.rs` and six MCP tools
  (`git_stash_list` / `git_stash_show` / `git_stash_apply` /
  `git_stash_abort` / `git_stash_finalize` / `git_stash_restore`) that
  turn `git stash` from a single-shot `pop` into an explicit
  apply → verify → finalize transaction. `git_stash_apply` refuses to
  run unless the working tree is clean (staged/unstaged empty; untracked
  files are allowed) so that a rollback is always total, keeps the entry
  on success, and auto-rolls back on conflict with the entry intact.
  `git_stash_abort` reverts every path the entry touches back to HEAD
  without dropping the entry. `git_stash_finalize` is the only drop path
  and always returns `dropped_sha` — the stash commit stays reachable
  until `git gc` prunes it, so `git_stash_restore(dropped_sha)`
  reattaches it to `refs/stash` (rejected when the sha is not
  stash-shaped or is already in the list). `git_reset` gains a `force`
  field: `mode="hard"` is now refused when stash entries exist and the
  working tree is dirty (the shape of a half-verified apply) unless
  `force=true` is passed. `stash push` / `stash pop` / bare `stash drop`
  / `stash clear` are permanently out of scope — parking work belongs to
  `git_worktree_add`, and every drop must surface its sha so nothing is
  silently discarded.

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.13.2] - 2026-07-24

### Changed

- **`.worktrees` default subdir literal — single-source-of-truth via
  `lds_core::DEFAULT_WORKTREES_SUBDIR`** — the default worktrees dir
  name was hardcoded as the string literal `".worktrees"` in a
  function-local `const` inside `resolve_worktrees_dir`, in the
  `Session::worktrees_dir` accessor doc comment, in the
  `resolve_worktrees_dir_falls_back_to_default_subdir_when_no_override`
  unit test, and in the `GitModule::worktrees_dir` doc comment on the
  sibling `lds-git` crate — four independent copies that would drift
  the moment the default changed. Promoted the constant to a
  module-level `pub const DEFAULT_WORKTREES_SUBDIR: &str` in
  `lds-session` and re-exported it from `lds-core` so downstream crates
  can reference the canonical value. Doc comments now use rustdoc
  intra-doc links (`[`lds_core::DEFAULT_WORKTREES_SUBDIR`]`) instead of
  repeating the literal; the test asserts against the constant. The
  `git_worktree_add` MCP tool description drops the literal (proc-macro
  attribute strings can't interpolate a `const`) and refers callers to
  `SessionConfig::worktrees_dir` for the effective path.
- **`crates/session/src/lib.rs` `SessionConfig::worktrees_dir` doc
  comment — remove internal Agent name reference from public API doc**
  — the doc comment previously named an internal pipeline gate when
  explaining why the target directory has to be gitignored. Reworded to
  describe the invariant generically ("a
  top-level `.worktrees` entry in the parent repo's `.gitignore` is
  the recommended coverage") so the public docs.rs surface does not
  leak orchestration-side terminology.

### Fixed

- **`git_cmd` / libgit2 — hang-proof timeout + spawn_blocking migration**
  — two independent bugs let `mcp__lds__git_commit` (and every git tool
  that shells out via `git_cmd`) wedge the caller for well over 100
  seconds and leave zombie git subprocesses behind. Both are fixed in
  this release.

  *Axis 1 — subprocess timeout + process group.* `tokio::process::Command`
  was configured with `kill_on_drop(true)` only, so SIGKILL on timeout
  reached the direct git child but nothing spawned by it (pre-commit
  hooks, `gpg`, `pinentry`, `husky`, `stylua`). Grandchildren survived,
  got reparented to launchd, and the outer `git commit` stayed alive
  waiting on them — the 10s timeout never fired in the worst case.
  A new shared `spawn_output` helper in `crates/git/src/lib.rs` now:
  sets `Command::process_group(0)` on Unix so the child leads a fresh
  group; captures the child pid before `wait_with_output()` is polled;
  on timeout, calls `libc::killpg(pid, SIGKILL)` explicitly so the
  entire process group dies together. All five shell-out sites
  (`git_cmd`, `git_cmd_combined`, `enumerate_changes`, `is_ignored`,
  `resolve_upstream`) route through it. `TIMEOUT_LOCAL` is bumped from
  10s to 30s — a single-shot ceiling that normal local git never
  approaches (it completes in milliseconds), sized so callers with
  legitimate reasons to run longer can thread a custom `Duration`
  through `git_cmd` explicitly. Timeout errors now carry the literal
  message `"git <subcmd>: timed out after Ns (SIGKILL sent to process
  group)"`. Adds `libc = "0.2"` as a `cfg(unix)` dependency.

  *Axis 2 — libgit2 to spawn_blocking (Isle pattern).* `Repository::open`
  and every operation reachable from a `git2::Repository` is a
  synchronous C call that blocks the calling thread on FS reads;
  `Repository` is not `Send` either. The previous `crates/git/src/read.rs`
  and `crates/git/src/remote.rs` modules invoked them directly from
  `async fn`, so any slow-disk libgit2 sweep occupied a tokio worker
  thread and could cascade-block other MCP tool calls on that runtime.
  `GitModule::status` / `log` / `diff` are now `pub async fn` that
  clone `Arc<Session>` into a `blocking(move || …)` closure backed by
  `tokio::task::spawn_blocking`; the synchronous bodies are split out
  as `status_sync` / `log_sync` / `diff_sync` free functions. The same
  treatment is applied to `branch_status` (revparse +
  `graph_ahead_behind` + `merge_base`) and the ahead/behind branch of
  `worktree_state` in `remote.rs`. Callers updated: three tool handlers
  in `crates/lds/src/main.rs` (`git_status` / `git_log` / `git_diff`)
  now `.await` the newly-async methods; 14 call sites in
  `crates/git/tests/git_integration.rs` gain `.await` before
  `.unwrap()`.

  Verification: `cargo test --workspace` (219 pass, 0 fail),
  `cargo clippy --workspace --all-targets` (0 warnings), integration
  suite includes all 12 commit-path variants, and the timeout literal
  message contract test now exercises the `spawn_output` helper
  (process_group + killpg on Unix).

### Security

## [0.13.1] - 2026-07-24

### Changed

- **`SessionConfig::worktrees_dir` — externalize session-scoped worktree
  root** — the `.worktrees` directory path used by `GitModule::worktree_add`
  and `session_release` was hardcoded as a string literal inside
  `crates/git`, scattered across doc comments / error messages / MCP tool
  descriptions with no override path. It is now sourced from
  `SessionConfig::worktrees_dir` (`Option<PathBuf>`), resolved once at
  `Session::new` with precedence: explicit config field → env
  `LDS_WORKTREES_DIR` → `<session_root>/.worktrees` (default; backward
  compatible). Absolute paths are taken verbatim; relative paths are
  anchored to the session root. The single documentation site for the
  setup expectation (parent repo must gitignore the target — otherwise
  worktree contents surface as untracked and can be swept into a
  `git add -A`) now lives on the `SessionConfig::worktrees_dir` field
  doc, with every downstream doc comment / error message / tool
  description referring back to it by name instead of duplicating the
  literal. Callers who relied on the `<root>/.worktrees` default see no
  behaviour change; callers who want to place worktrees on a separate
  volume (SSD, ramdisk, external drive) can now set `LDS_WORKTREES_DIR`
  without patching the crate.

### Fixed

- **`git_cmd` / `git_cmd_combined` — async migration with tokio timeout**
  — the `crates/git` shell-out helpers used blocking
  `std::process::Command::output()` inside async MCP handlers, holding
  the state `RwLock` read guard and freezing the entire lds MCP server
  whenever a network git subcommand (`fetch` / `ls-remote` / remote
  `rev-parse` / `branch_status` / `is_pushed` / `unpushed_commits` /
  `tag_pushed`) hung. Both helpers are now `async fn` built on
  `tokio::process::Command` + `tokio::time::timeout`, and every
  callsite in `crates/git/src/{lib,read,remote,reset,session,write}.rs`,
  `crates/lds/src/main.rs`, and `crates/publicity/src/lib.rs` has been
  propagated with `.await`. New timeout constants `TIMEOUT_LOCAL`
  (`Duration::from_secs(10)`, for cheap ops like `status` / `log` /
  `diff` / `rev-parse HEAD` / `worktree list` / `commit` / `merge` /
  `branch delete` / `reset` / `for-each-ref` / `rev-list --count`) and
  `TIMEOUT_NETWORK` (`Duration::from_secs(60)`, for `fetch` /
  `ls-remote` / remote `rev-parse`) are selected per callsite.
  `kill_on_drop(true)` is set on every spawn so the subprocess is
  killed when the timeout fires. Timeout errors carry the literal
  message `"git <subcmd>: timed out after Ns"` so grep and tests can
  identify the variant without introducing a typed enum (K-239 で
  decided). Two new unit tests
  (`git_cmd_reports_timeout_with_literal_message` /
  `git_cmd_combined_reports_timeout_with_literal_message`) and 19
  existing integration tests (converted to `#[tokio::test]`) all pass.

## [0.13.0] - 2026-07-22

### Added

- **`git_commit` — dotfile / dot-dir safeguard** — the `git_commit`
  MCP tool now classifies every candidate path against a `.`-prefixed
  component check before staging. Untracked entries that are **not** in
  `.gitignore` (`.env` at root, `.claude/CLAUDE.md`,
  `workspace/.journal.db`, `foo/.hidden`, …) are dropped from staging
  and surfaced in the new `dotfile_skipped` response field; a warning
  entry is added to `dotfile_warnings` so pre-publish review can see
  what was filtered. Untracked entries that **are** in `.gitignore`
  stay silent (matches `git add -A` behaviour). Tracked dotfile
  changes are still committed — but reported the same way so
  unintended edits to `.gitignore` / `.github/workflows/*.yml` /
  `Dockerfile` / etc. are visible at the commit boundary, not after
  the release ships. The classifier walks nested paths, so a dotfile
  inside an untracked non-dot directory (`data/.hidden`,
  `workspace/.journal.db*`) is caught rather than collapsed into a
  single `?? dir/` porcelain record.
- **`git_commit force_dot` — explicit override flag** — new optional
  boolean on the `git_commit` MCP request. Default `false` keeps the
  safeguard on; `true` suppresses the entire mechanism (every
  candidate is staged verbatim, no warnings emitted). Reserved for
  the case where the caller genuinely intends to commit a dotfile
  (bootstrapping `.gitignore` in a fresh repo, promoting a
  hand-vetted `.github/workflows/ci.yml`, etc.).
- **`CommitOutput` gains `dotfile_warnings` + `dotfile_skipped`** — two
  new fields on the JSON response (both `#[serde(default)]`, so the
  schema stays forward-compatible for callers on the old shape).
  `DotfileWarning` carries `{path, tracked, in_gitignore}` per entry.

### Changed

- **`git_commit` default behaviour with `paths=None`** — the sweep now
  filters dotfiles under the safeguard before the actual `git add`.
  Callers that previously relied on `git add -A` grabbing untracked
  `.env` / `.claude/` / nested `workspace/.journal.db` etc. will
  observe those files skipped (with a warning) instead of committed.
  Pass `force_dot: true` to restore the pre-0.13 sweep semantics.
- **`GitModule::commit` signature — new `force_dot: bool` parameter** —
  breaking change for direct `lds-git` library consumers; the MCP wire
  contract (`git_commit` tool) stays backward compatible via an
  optional `force_dot` field on `GitCommitReq` (defaults to `false`,
  matches the safeguard-on branch).

### Deprecated

### Removed

### Fixed

### Security

## [0.12.0] - 2026-07-21

### Added

- **`git_log` — author / paths / since / grep filters** — the `git_log`
  MCP tool now takes four optional narrowing fields (all AND-combined):
  `author` (case-sensitive substring against `"Name <email>"`),
  `paths` (git pathspec list; a commit is kept when its diff against its
  first parent touches at least one entry), `since` (cutoff for
  `commit.author_time`, accepts either a unix epoch integer or an RFC 3339
  string like `"2026-07-14T00:00:00Z"` / `"2026-07-14T09:00:00+09:00"`),
  and `grep` (case-sensitive substring against the full commit message).
  `max_count` still caps the post-filter result count and defaults to 20.
- **`CommitEntry` gains `author` + `timestamp` fields** — every commit
  entry returned by `git_log` and `git_unpushed_commits` now includes the
  author string (`"Name <email>"` form) and the commit author time as a
  unix epoch integer, so callers can filter / sort without a second call.
- **`LogFilters` re-export from `lds-git`** — new public struct on the
  library surface for programmatic callers building narrowed log queries.
- **`chrono` dependency on the `lds` crate** — pulled in with
  `default-features = false, features = ["std"]` to parse RFC 3339
  timestamps in the `git_log.since` wire field. Already present in the
  workspace lockfile transitively; no new fetch on `cargo build`.

### Changed

- **`GitModule::log` signature — `log(max_count)` → `log(LogFilters)`** —
  breaking change for direct `lds-git` library consumers; the MCP wire
  contract (`git_log` tool) stays backward compatible via optional fields
  on `GitLogReq` (all new fields default to `None`, existing `{max_count}`
  calls behave identically).

### Deprecated

### Removed

### Fixed

### Security

## [0.11.0] - 2026-07-18

### Added

- **`GitModule::commit`: transactional per-file commit via `other_staged` mode** —
  extend the commit signature to accept an explicit `paths` list plus an
  `other_staged: {Stop, Restage}` mode. When the caller supplies `paths`,
  `Stop` (default) aborts with an unchanged index if paths outside the
  requested set are already staged; `Restage` unstages the intruders,
  commits, then re-stages them so pre-existing staged work survives the
  round-trip. Wired through the `lds` MCP `git_commit` tool as an
  `other_staged` string parameter; `paths` omitted or empty keeps the
  previous `git add -A` sweep behaviour. New integration tests cover the
  three modes plus the "unstaged noise ignored" boundary.
- **`OtherStagedMode` public export from `lds-git`** — new enum re-exported
  alongside `ResetMode` etc., serde-compatible with snake_case wire values
  (`"stop"` / `"restage"`).

### Fixed

- **`crates/sandbox/src/fs.rs::edit_replace_all` fixture literal** — swap
  the `"aa"` placeholder for `"foo"` so downstream `secret-pre-commit-checker`
  persona-id sweeps (word-regex `\baa\b`) no longer collide with the test
  fixture.

## [0.10.0] - 2026-07-17

### Added

- **`publicity` MCP tool + `lds-publicity` crate** — classify per-platform
  publicity for the current session root, returning a canonical value in
  `{PUBLIC, PRIVATE, INTERNAL, LOCAL, NOT_GIT, FORKED, AMBIGUOUS, UNKNOWN}`
  per platform. Phase 1 supports `github` (via `git remote` + `gh repo view`)
  and `crates` (via `Cargo.toml` `publish` field inspection). Without an
  argument the tool probes every applicable platform; pass
  `platform: "github"` / `"crates"` to restrict to one. Removes the
  dependency on a project-side `tasks/repo-classify` recipe: downstream
  commit gates can invoke `mcp__lds__publicity` directly.
- **`publicity`: `NOT_GIT` value** — new eighth variant on the
  `Publicity` enum, returned by `detect_github` when the session root
  is not a git repository at all (no `.git`, or the repository cannot
  be opened). Distinct from `LOCAL`, which now specifically means
  "git repo present but no remotes configured". Lets callers tell
  "path has no .git" from "git init done, no push target" without
  inspecting `reason`.
- **`lds-publicity` opts in to `#![warn(missing_docs)]`** — every
  public item now carries a `///` docstring, so `cargo rustdoc
  --all-features -- -D missing_docs` and downstream `code-doc-as-
  design-discipline` gates are satisfied for the new crate.
- **`GhModule::is_authenticated` / `GhModule::repo_visibility`** — probe
  for `gh auth status` and fetch `visibility,isFork,parent,url,nameWithOwner`
  as a JSON string. Used by `lds-publicity` to classify the github
  platform without swallowing auth failures.
- **`Cargo.toml [workspace.package].{description,documentation}`** — added
  for crates.io / docs.rs metadata completeness (`cargo-precheck` gate).
- **`publicity`: crates.io live registration check** — when a Cargo.toml
  declares publishable (`publish` field absent, `= true`, or an array
  containing `crates-io`) the classifier now probes crates.io via
  `curl https://crates.io/api/v1/crates/<name>` to distinguish
  `PUBLIC + registered` from `AMBIGUOUS + declared-but-unpublished`
  (yanked, or first release not yet cut). Non-fatal on offline / missing
  `curl`; falls back to the declared value with a note in `reason`.
- **`publicity`: `underlying_visibility` field for FORKED results** —
  fork classification now surfaces the underlying repository's raw
  visibility (`PUBLIC` / `PRIVATE` / `INTERNAL` / `UNKNOWN`) at the top
  level so callers can distinguish a public fork from a private one
  without inspecting `detail`. Absent for non-FORKED results.

### Changed

- **`GhModule::release_list`: emit JSON, not tab-separated text** — the
  method now passes `--json name,tagName,isLatest,isDraft,isPrerelease,publishedAt,createdAt`
  to `gh release list`, matching the JSON contract documented on the
  method and shared by the sibling `run_list` / `workflow_list` methods.
  Fixes the pre-existing `t1_release_list_returns_json` failure.

### Deprecated

### Removed

### Fixed

- **`crates/outline/src/lib.rs` crate-root docstring** — dropped an
  internal cross-repo reference that would have shipped in the
  crate's rustdoc / crates.io tarball. Reworded to keep the
  design-intent sentence without pointing at private tooling.
- **`crates/publicity/src/lib.rs` rustfmt drift** — 4 blocks
  reformatted (imports, match arms, string continuations) so
  `cargo fmt --check` is clean.

### Security

## [0.9.0] - 2026-07-05

### Changed

- **Bump `journal-mcp-rmcp` `0.5.0` → `0.6.0`** — upstream migration to
  `rusqlite = "0.37"` (`libsqlite3-sys 0.35`), `mini-app-core 0.16`, and
  `Store::list`. lds `crates/journal/src/module.rs` handler is unchanged;
  the bump propagates through the SDK boundary as source-compatible.
- **Bump `outline-mcp-rmcp` `0.9.1` → `0.10.0`** — upstream moved
  `BookRepository` / `ChangeLogRepository` to `#[async_trait]` and backed
  the snapshot subsystem with `ai-store-sqlite` (`Store`,
  `SnapshotDumpSink`). Wiring is auto-lazy in the upstream server; lds
  `crates/outline/src/module.rs` handler is unchanged. Existing
  `.snap.*.json` files on disk stay accessible after running
  `outline-mcp migrate-snapshots --shelf <path>` once (idempotent).

### Deprecated

- **`[[export]] route = "outline"` in lds config** — deprecated in favor
  of the in-process `lds-outline` SDK integration added in v0.7.0.

  Before v0.7.0 the way to reach outline-mcp through lds was to declare a
  `[[route]] name = "outline"` and re-expose its snapshot / history tools
  via `[[export]]`. The SDK integration replaces that, and leaving the
  export block in place silently **shadows** it for the exported names:
  `call_tool` dispatch checks `[[export]]` before the direct-embed
  delegation, so a config like

  ```toml
  [[route]]
  name = "outline"
  command = "outline-mcp"

  [[export]]
  route = "outline"
  tools = ["snapshot_create", "snapshot_list", "snapshot_dump",
           "snapshot_dump_all", "snapshot_tag", "snapshot_diff",
           "book_history"]
  ```

  routes `outline_snapshot_*` and `outline_book_history` to a subprocess
  while `outline_shelf` / `outline_select_book` / `outline_toc` /
  `outline_dump` / `outline_node_*` go through the SDK. The two hold
  separate `selected` state, so `outline_select_book` from the SDK path
  never reaches the subprocess and the exported snapshot tools return
  `-32602: No book selected` right after a successful select.

  **Migration**: remove the `[[export]] route = "outline"` block (and the
  `[[route]] name = "outline"` block, if nothing else needed it) from the
  lds config, then restart the MCP client. All `outline_*` tools then flow
  through the SDK and share one `selected` state.

### Removed

### Fixed

- **`libsqlite3-sys` `links = "sqlite3"` conflict** when combining the
  journal and outline chains — resolved by the two upstream bumps above,
  which unify the graph on `libsqlite3-sys 0.35.0` via `rusqlite 0.37.0`.
  Closes [ynishi/local-develop-server#1](https://github.com/ynishi/local-develop-server/issues/1).

### Security

## [0.8.0] - 2026-07-02

### Changed

- **Journal module refactored to SDK-consumer pattern** — the 17 journal
  tools are no longer implemented as inline `#[tool]` handlers in
  `crates/lds/src/main.rs`. Instead, `lds-journal` now depends on
  `journal-mcp-rmcp = "0.5.0"` and wraps `JournalMcpServer` in a thin
  `JournalModule` (~150 LOC) that lds's `ServerHandler` composition
  points (`list_tools` / `call_tool` / `list_resources` /
  `read_resource`) forward through. Journal tool names already carry the
  `journal_` prefix in-crate, so no name rewriting is needed. This
  matches the `lds-outline` shape and removes ~550 lines of
  hand-maintained port code from `crates/lds/src/main.rs`.
- `lds-journal` no longer re-exports `journal-mcp-core`; consumers that
  need SDK types should depend on `journal-mcp-core` directly.

### Removed

- `lds_journal::tools` module (17 Params structs + `ChapterListRow` /
  `JournalInfoResult` helpers). All parameter parsing now lives in
  `journal-mcp-rmcp` and reaches lds through the standard MCP wire
  format.
- `JournalModule::enable_file_projection` / `enable_file_projection_at`
  — startup-time file projection is now passed as `Option<PathBuf>` to
  `JournalModule::new`. Runtime attach/detach continues to work through
  the `journal_projection_*` MCP tools.

## [0.7.0] - 2026-07-02

### Added

- **Outline module (`lds-outline` crate)** — thin wrapper around
  `outline-mcp-rmcp::OutlineMcpServer` that forwards the 21 outline tools
  (`shelf` / `select_book` / `toc` / `checklist` / `dump` / `node_*` /
  `snapshot_*` / `book_history` / `import` / `gen_routing`) through lds
  under an `outline_` name prefix (e.g. `outline_shelf`,
  `outline_node_create`). Follows the same SDK-consumer shape that
  `lds-journal` established for `journal-mcp-core`.
- **Outline resources (`outline://guides/*`)** — bundled guides from the
  upstream server are exposed via lds `list_resources` / `read_resource`
  alongside the existing `lds://` URIs.
- **Shelf root resolution** — the outline module rooted at
  `$HOME/.config/outline-mcp/books` by default (matches the standalone
  `outline-mcp` binary, so Outline Books remain a global cross-project
  SoT), overridable via `LDS_OUTLINE_SHELF_DIR`.

### Changed

- **Consolidated MCP surface** — clients that previously wired an
  `outline` MCP server alongside `lds` in `.mcp.json` can drop the
  separate server entry; the outline tools now reach them as
  `mcp__lds__outline_*`.

## [0.6.1] - 2026-07-01

### Added

- **`notifications/tools/list_changed` support** — `ServerCapabilities` now
  advertises `tool_list_changed`; lds emits the notification after
  `session_start`, `mcp_route_register`, `mcp_route_remove`, and
  `mcp_export_refresh` so spec-compliant clients (Claude Code included)
  refresh their tool list without a restart.
- **Startup-time eager router / export materialization** — the router and
  export registry are wired during MCP server startup (using `startup_cwd`)
  so declared `[[route]]` / `[[export]]` blocks in
  `~/.config/lds/config.toml` are visible on the caller's very first
  `list_tools` fetch, not just after a lazy auto-start.

### Changed

- **`ExportRegistry::refresh` fan-out is now parallel** — per-route
  `list_tools` calls run via `futures::future::join_all`, then the
  collision / limit checks apply to the merged result in the original
  declaration order. Worst-case latency drops from
  `sum(timeout_secs × routes)` to `max(timeout_secs)` (holistic Finding 2).

### Fixed

- **`ROUTING_DOC` `[[export]]` example uses the correct `tools` array**
  form — the resource at `lds://docs/routing` previously showed
  `tool = "search_notes"` (singular string), which does not match the
  actual `ExportConfig` schema (`tools: Vec<String>`). Config files
  following the doc verbatim produced `missing field 'tools'` at parse
  time.
- **`RouteClient::spawn` honors `timeout_secs` for the MCP handshake** —
  the subprocess-start / rmcp handshake path is now wrapped in
  `tokio::time::timeout(self.timeout_secs, ...)`, closing the gap where a
  stalled handshake could hang `wire_router_and_exports` indefinitely
  despite a configured per-route timeout.

## [0.6.0] - 2026-07-01

### Added

- **MCP routing + export gateway** — new `crates/router` crate exposes routing
  primitives (`McpRouter`, `RouteClient`, `RouteConfig`, `RouterError`,
  `ExportRegistry`) so lds can proxy calls to external MCP servers via a single
  session-bound gateway. Six new tools on the lds surface: `mcp_call(uri, args)`,
  `mcp_route_list`, `mcp_route_register`, `mcp_route_remove`, `mcp_export_list`,
  `mcp_export_refresh`. URI form is `<route>://<tool>`; `lds://` is reserved and
  rejected up-front (`RouterError::SelfLoop`).
- **`[[route]]` / `[[export]]` sections in `config.toml`** — routes and exports
  live in the shared `~/.config/lds/config.toml` (user-global) and
  `<session_root>/config.toml` (project-local overrides by `name` / `route`).
  Unknown top-level keys are ignored so router config coexists with existing
  `[recipes]` / `[paths]` sections. `${LDS_SESSION_ROOT}` is expanded in `args`
  and `env` values only.
- **Declared upstream tools re-exported with prefix** — `[[export]]` blocks
  materialize upstream tools into the caller's `list_tools` as `<prefix><tool>`
  (default prefix `<route>_`). Export count is capped at 16 by default; prefix
  collisions and lds built-in name collisions fail `session_start`.
- **`lds://docs/routing` MCP resource** — full routing / export design + usage
  doc as `text/markdown`, alongside `lds://docs/multi-session`.

### Changed

- **`build_session_modules` split into `start_session_locally` (sync) +
  `wire_router_and_exports` (async)** — the session write lock is now held
  only for local module wiring; upstream `list_tools` calls run lock-free.
- **rmcp workspace features bumped to `["server", "transport-io", "client",
  "transport-child-process"]`** — enables client-side subprocess transport
  used by `RouteClient`. `crates/lds/Cargo.toml` dev-dep duplicate removed.

### Fixed

- **`RouteClient::list_tools` now honors the per-route `timeout_secs`** — a
  hung upstream can no longer block `session_start` indefinitely; times out
  with `RouterError::Timeout` (default 30 s).

## [0.5.1] - 2026-07-01

### Added

- **`session_start` accepts an optional `alias`** — pass an alias when
  starting the default session so it can be addressed later by
  `session_describe` / `session_doctor` / `session_close` /
  `session_alias_set`. The field was already present on `SessionConfig` and
  wired through `session_create`; `session_start` now propagates it too.

### Changed

- **`session_start` return payload is JSON** — `session_start` now returns a
  structured `{session_id, alias, root, is_default}` object, matching
  `session_create`. Callers that parsed the previous
  `"session started: root=..., id=..."` text string need to switch to the
  JSON fields.

### Deprecated

### Removed

### Fixed

- **`session_start` no longer discards the alias field** — `SessionConfig`
  had an `alias` slot but `session_start` hard-coded it to `None`, so the
  default session could never be addressed by alias through the primary
  entry point. Fixed by reading `req.alias` and forwarding it into
  `SessionConfig`.

### Security

## [0.5.0] - 2026-07-01

### Added

- **`crates/session` — multi-session ledger** — `LdsState` now keeps a
  `HashMap<session_id, Arc<Session>>` plus a separate alias map and an
  implicit default session. `create_session` / `resolve` / `set_alias` /
  `unset_alias` / `close` / `list_sessions` / `describe` form the ledger API;
  `Session` gained `alias` (interior-mutable via `RwLock`), `created_at`,
  `last_used_at`, and a `touch()` hook. New error variants
  `CoreError::SessionNotFound` and `CoreError::AliasConflict`. Existing
  `start_session` is preserved as a backward-compatible alias for
  `create_session(_, true)` so legacy `session_start` callers keep working.
- **`crates/session` — `LdsState::doctor`** — 7-check health probe per session
  (`root-exists`, `git-bound`, `journal-db-writable`, `stale-lock`,
  `ownership-drift`, `root-conflict`, `ledger-leak`) with a 3-valued verdict
  (`CheckStatus::Ok / Warn / Fail`). Returns `DoctorReport` containing the
  per-check evidence string. `tempfile` is now a runtime dependency (probed
  via `NamedTempFile::new_in` for the writability check).
- **`crates/lds` — 7 new MCP tools** — `session_create`, `session_list`,
  `session_describe`, `session_alias_set`, `session_alias_unset`,
  `session_close`, `session_doctor`. Each addresses a session by either
  `session_id` or `alias`; `session_doctor` accepts `key="all"` (or omitted)
  to scan every session. All payloads are pretty-printed JSON via the shared
  `json_result` helper.
- **`crates/lds` — MCP resources for multi-session observation** —
  `ServerCapabilities` now declares `enable_resources()`. New resources:
  `lds://sessions` (full ledger), `lds://sessions/doctor` (all-session
  doctor reports), `lds://sessions/{key}` (single session by id or alias),
  `lds://sessions/{key}/doctor` (single doctor), and `lds://docs/multi-session`
  (embedded design / usage doc). Resource templates expose the
  `lds://sessions/{key}` and `lds://sessions/{key}/doctor` URI shapes for
  client discovery.

### Changed

- **`crates/core` — re-export surface expanded** — `lds-core` now re-exports
  `CheckStatus`, `DoctorCheck`, `DoctorReport`, and `SessionEntry` alongside
  the existing `Session` / `LdsState` / `SessionConfig` / `CoreError` /
  `SessionError` surface. No breaking change for existing consumers.
- **Internal path deps bumped to `version = "0.5.0"`** — every workspace
  member's path-pinned dependency reference (`lds-session`, `lds-core`,
  `lds-git`, `lds-gh`, `lds-recipe`, `lds-sandbox`, `lds-journal`) advanced
  in lockstep with the workspace version bump.

### Deprecated

### Removed

### Fixed

### Security

## [0.4.0] - 2026-06-22

### Added

- **`crates/session` — new `lds-session` sub-crate** — split `Session` /
  `SessionConfig` / `SessionError` / `CoreError` / `LdsState` / `session_id_new`
  out of `lds-core` into a self-contained crate. `lds-core` re-exports the
  moved types via `pub use lds_session::*` so existing `use lds_core::Session;`
  callers compile unchanged. Provides the foundation for upcoming session-mcp
  separation and KV primitives.
- **`crates/journal` — new `lds-journal` crate integrating `journal-mcp-core`
  v0.4.0 SDK** — adds 17 MCP tools (`journal_open_chapter`, `journal_append_section`,
  `journal_close_chapter`, `journal_tail`, `journal_chapter_list`,
  `journal_open_chapters`, `journal_progress_of`, `journal_append_progress`,
  `journal_grep`, `journal_import`, `journal_info`, `journal_projection_attach`,
  `journal_projection_detach`, `journal_projection_rebuild`,
  `journal_schema_list`, `journal_schema_load`, `journal_schema_show`).
  `JournalModule` is session-scoped: the database lives under the session
  root at the conventional per-session journal path.
  FileProjection is env-gate opt-in (`LDS_JOURNAL_FILE_ENABLE` /
  `LDS_JOURNAL_FILE_OUTPUT_PATH`). `journal-mcp` standalone binary unchanged.

### Changed

- **`crates/core` — `Session` lifecycle types moved to `lds-session`, re-exported
  via `pub use`** — `lds-core` becomes the public facade, `lds-session` is the
  internal implementation. Downstream consumers (`lds-git` / `lds-gh` /
  `lds-recipe` / `lds-bin`) require no changes.
- **workspace members: 6 → 8** — `crates/session` and `crates/journal` added.
  Internal path deps include `version = "0.3.2"` per project convention.

### Deprecated

### Removed

### Fixed

### Security

## [0.3.2] - 2026-06-16

### Added

- **`crates/git` — 3 new MCP tools** — adds `git_diff(staged: bool)` (separates
  HEAD-vs-index from index-vs-worktree), `git_reset(working_dir, mode, target)`
  (soft / mixed / hard reset with ownership check), and `git_session_release`
  (adopts orphan worktrees from a previous session).
- **`crates/git` — typed `Output` structs for every method** — `StatusOutput`,
  `DiffOutput`, `BranchStatusOutput`, etc., serde-derived in `output.rs` as the
  shared shape boundary. lds MCP wire shape is now uniform pretty-printed JSON
  via `json_result()` for every `git_*` tool.
- **`crates/git` — status partitioning** — `git_status` partitions
  `staged` / `unstaged` / `untracked` via `git2::StatusOptions` instead of
  flattening the Status debug flags.

### Changed

- **`crates/git` — `lib.rs` split into `read` / `remote` / `write` / `reset` /
  `session` modules** with `output.rs` as the shared shape boundary. `lib.rs`
  shrinks from 309 to ~25 lines of module declarations.
- **`crates/git` — every method return type switched from plain-text `String`
  to typed `Output` structs** (breaking change for direct `lds-git` library
  consumers; lds MCP callers see uniform pretty-printed JSON, no change in
  observed behavior). Tests rewritten for typed assertions; `e2e_mcp` parses
  the JSON envelope.

## [0.3.1] - 2026-06-13

### Fixed

- **`crates/gh` — `gh_workflow_view` upstream impl bug** — the v0.3.0 impl
  invoked `gh workflow view --json ...`, but the `gh workflow view` subcommand
  does NOT accept `--json` (only `--ref` / `--web` / `--yaml`). Switched to
  `gh api repos/{owner}/{repo}/actions/workflows/{name_or_id}` against the
  GitHub REST API. Input is now restricted to a numeric workflow ID or
  workflow file name (e.g. `ci.yml`); workflow display names are no longer
  resolved (use `workflow_list` first if needed). Return shape is the full
  REST workflow object (`id`, `name`, `path`, `state`, timestamps, URLs).
- **`crates/gh` — `gh_pr_checks` upstream impl bug** — the v0.3.0 impl passed
  `--json name,status,conclusion,link,workflow`, but `gh pr checks --json`
  exposes neither `status` (renamed to `state`) nor `conclusion` (replaced by
  `bucket`, the outcome category: `pass` / `fail` / `pending` / `skipping` /
  `cancel`). Replaced with `name,state,bucket,link,workflow`.

## [0.3.0] - 2026-06-13

### Added

- **`crates/gh` — 8 additional read-only tools** — adds `gh_run_view`,
  `gh_run_log_failed`, `gh_run_jobs`, `gh_release_view`, `gh_release_list`,
  `gh_workflow_list`, `gh_workflow_view`, `gh_pr_checks`. All inherit the v0.2.0
  invariants: per-call `gh auth status` check (no caching),
  `Command::new("gh").args(&[...])` with shell=false, and structural read-only
  (write ops like `gh run cancel` / `gh release create` / `gh pr merge` remain
  absent). `gh_run_log_failed` parses `gh run view --log-failed` text output into
  `{ failed_steps: [{ job_name, step_name, log_tail }] }`. MCP tool surface grows
  from 8 to 16 gh tools.

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [0.2.0] - 2026-06-13

### Added

- **`crates/gh` — new `lds-gh` crate with `GhModule` (GitHub CLI subprocess wrapper)** — adds a read-only MCP plugin for `gh` CLI operations. Exposes 8 tools: `gh_auth_status`, `gh_pr_list`, `gh_pr_view`, `gh_pr_diff`, `gh_issue_list`, `gh_issue_view`, `gh_repo_view`, `gh_run_list`. Every tool invocation runs `gh auth status` before the subprocess call and returns a typed authentication error when unauthenticated. All subprocess calls use `Command::new("gh").args(args)` (shell=false, arg-by-arg) — no string concatenation or `sh -c`. Write operations (`gh pr create` / `gh issue create` / `gh release create` / `gh pr merge`) are structurally absent from both `GhModule` and the MCP tool router; they are never exposed as callable tools.
- **README: `### Gh (read)` section added** — documents the 8 read-only `gh_*` tools with parameters and the write-operations exclusion rationale.
- **README: `crates/gh` row added to Crate Structure** — `gh/ lds-gh GhModule (gh CLI subprocess wrapper, read-only API, auth fail-fast)`.
- **Publish metadata for all 5 crates** — added `description` / `license` / `authors` / `repository` / `homepage` / `keywords` / `categories` (workspace-inherited where shared, per-crate `description`). License changed from `MIT` to `MIT OR Apache-2.0` (dual, matching common Rust crate convention). Repository / homepage URLs point to `https://github.com/ynishi/local-develop-server`. `LICENSE-MIT` and `LICENSE-APACHE` files added at the repo root.

### Documentation

- **`docs/plugin-recipe-authoring.md`: §2.1-§2.3 added — Justfile placement, multi-file patterns, anti-patterns** — clarifies that lds's `find_justfile()` matches the same canonical filename set as just itself (`justfile` / `Justfile` / `.justfile`); arbitrary `.just` filenames are not picked up by either tool's default search and must be reached via the parent justfile's `import` / `mod` directive. Adds a 4-row decision table for splitting recipes across files (project root / sub-dir with canonical filename / arbitrary filename via `import` / module via `mod`) and the corresponding anti-patterns (extending `find_justfile()`, pointing wire args at a single `.just` file, expecting lds to serve `{root}/scripts/build.just` directly). Resolves issue 9d986c99 — investigation confirmed that the existing resolve chain already covers all legitimate placements; no code changes required.
- **README: removed internal framing for a public-facing first read** — the lead paragraph, architecture diagram, "Consolidation Roadmap" section, and "Quantitative Justification" table previously referred to sibling MCP servers and in-house pipeline subagents by name, plus an internal-only metric table. All such references have been replaced with a neutral "Why one process?" paragraph and a simple Roadmap table describing the capability scope of each stage.
- **README: rewritten in English, License section updated to dual MIT OR Apache-2.0** — the Session / Resolve Chain / Output Safety sections previously carried Japanese prose; rewritten in English to match the repo-wide doc language policy. The License section now points to both `LICENSE-APACHE` and `LICENSE-MIT` (was MIT-only).
- **README: Git (write) section synced with implementation** — the table previously labelled `Git (write) — S1 in progress` with all six tools marked `planned` was out of date. The six write tools (`git_commit`, `git_merge`, `git_branch_delete`, `git_worktree_add`, `git_worktree_remove`, `git_worktree_list`) have been implemented and exposed via the MCP tool router since earlier in 0.1.0 development (verified by `cargo test --test e2e_mcp` 8/8 pass on 2026-06-01). README now describes the session-scoped write safety contract and drops the stale `Status` column. The Crate Structure block gained the missing `sandbox/ lds-sandbox` row, and Consolidation Roadmap marks S1 as ✅ done.

### Changed

- **lds-recipe: `RecipeError::Just(String)` split into two typed variants** — `JustDumpFailed { justfile: PathBuf, stderr: String }` (subprocess non-zero exit) and `JustDumpParse { justfile: PathBuf, source: serde_json::Error }` (JSON parse failure). The old `Just(String)` catch-all is removed. `dump_justfile` and `merged_recipes` now return `Result<_, RecipeError>` instead of `anyhow::Result`; callers that need `anyhow::Error` add `.map_err(anyhow::Error::from)` at the boundary.
- **lds-core: `uuid_v4()` renamed to `session_id_new()`** — the private helper that generates `{nanos_hex}-{pid_hex}` identifiers was renamed to reflect that it produces a lightweight session-ownership token, not an RFC 4122 UUID. The generated format is unchanged; `Session::id()` consumers are unaffected.
- **lds (test): `git_status_round_trip` assertion refined to two-phase structural contract** — replaced the trivial `contains("\n") || contains("CURRENT")` OR-chain with a clean-phase check (empty string or `Status(…)` entry) followed by a dirty-phase check that writes an untracked file and asserts `Status(` and `dirty.txt` both appear in the output.
- Derive `Debug + Default` for `SessionConfig` and switch call sites to `..Default::default()` spread — eliminates K-87 (struct literal breakage on field addition).
- Extracted `Session::ensure_alive()` to core crate and introduced typed `SessionError`; `RecipeError::SessionRootGone(PathBuf)` was replaced by `RecipeError::Session(#[from] SessionError)` (transparent Display). K-239 recovery error message string preserved verbatim through the wrapper chain.
- **lds-core: migrated from `anyhow` to `thiserror`** — introduced `CoreError` with two typed variants (`RootNotFound(PathBuf)` / `NoSession`); `anyhow` dependency removed from `crates/core/Cargo.toml`. `Session::new`, `LdsState::start_session`, and `LdsState::session` now return `Result<_, CoreError>`. Consumer call sites are unaffected: `Display` output of both variants matches the previous `bail!`/`anyhow!` message strings verbatim.

### Fixed

- **Session root existence check on recipe calls (K-239)**: `recipe_run`, `recipe_list`, and `recipe_list_plugins` now verify that the session root directory still exists before executing. When the root has been removed (e.g. a worktree was deleted while the session was still active), callers receive a clear error — `"session root path no longer exists, please call session_start again: <path>"` — instead of an opaque `just --dump` failure. Call `session_start` with a valid root to recover.
- **session_start now succeeds after the previous session's root has been removed** — `try_plugin_call` is bypassed for `session_start`, mirroring the auto-start gate exemption (K-239 regression fix).
