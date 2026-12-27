# Release notes

Changes since v0.3.0.

Last update: 2026-12-27, main at `1d9ecb8`

## Features

- **Command lists get their filters.** The pre-bash hook rewrites each command of a list: `cd x && rg foo`, `a; b`, `a || b`, and one command per line. A command that has a filter runs through `engraph run`, and the rest of the list stays as written. `engraph run` exits with the code of the command, so `&&` and `||` branch the same way. A command with a redirect, a comment, or a pipe into a command that reads the bytes (`rg x | cut -f1`) stays as written, and a list with a group, subshell, loop, conditional, background job, or command substitution is not rewritten. Before, the hook skipped every list, which held most of the `rg` and `cat` output in recent sessions.
- **Bash output in gain.** A new PostToolUse(Bash) hook, `engraph hook post-bash`, records the tokens of the output of each Bash call as a `hook` / `bash_output` row in `engraph gain`. Next to the `wrapped_cmd` rows, it shows how much of the Bash output the filters see. The tokens are counted in a detached child process, so the hook returns in approximately 10 ms. It does not count as savings. The install scripts add the hook.
- **Python edits in gain.** The pre-bash hook counts the Python heredoc scripts that read a file and write it back, the edits that the Edit tool makes, as `hook` / `python_edit` rows. It does not block them.
- **Worktree overlays.** Each git worktree of a repo reads its own view of the code graph: the base graph, with an overlay of the files that the worktree changed against the base commit. Only the base checkout (the main worktree, or the checkout that `engraph index --full` records) writes the base graph. `engraph index` and `--if-changed` in any other worktree write only the overlay of that worktree, so a session in one worktree does not replace the graph that the others read. `engraph index --overlay` indexes only the crates, packages, or modules that hold the changed files. The first index run of a project always writes the base, which is also how a bare-repo layout gets one. Schema v19 to v21.
- **Stable symbol ids.** Symbol ids no longer depend on the machine, the checkout directory, or the version of the indexed package. The loader pins the version field of rust-analyzer, scip-typescript, scip-go, and semanticdb ids, and a Java package with an empty name gets the project as its version. scip-python gets `--project-name` from `[project].name` (or `[tool.poetry].name`) in `pyproject.toml`, else from the name of the main worktree. A load warns when another project already defines symbols in the same package. These rules change the ids one time: `engraph index` names each project that has rows from older rules and recommends a full index run of it (schema v18).
- **Rust, TypeScript, and JavaScript in the Bazel symbol pass.** `--bazel-symbols` counts Rust targets (`rust_library`, `rust_binary`, `rust_test`, `rust_proc_macro`, and the like, not toolchain rules) and `ts_project`, `ts_library`, `js_library`, `js_binary`, and `js_test` targets. Set `ENGRAPH_BAZEL_SCIP_RUST_CMD` or `ENGRAPH_BAZEL_SCIP_TS_CMD` to run your own command. Without one, engraph runs rust-analyzer on the root `Cargo.toml`, and scip-typescript `--infer-tsconfig` when the root has `node_modules`, and it removes the `tsconfig.json` files that `--infer-tsconfig` wrote. The `node_modules` link targets of rules_js do not count as TypeScript targets. `docs/examples/scip-typescript-bazel-index.sh` installs the packages, indexes the JavaScript that no tsconfig covers, and names the fix when the pnpm on `PATH` cannot read the lockfile.
- **Node heap ceiling.** scip-python and scip-typescript get a 12 GB heap ceiling through `NODE_OPTIONS`, for `engraph index` and for `--bazel-symbols`. Set `ENGRAPH_NODE_HEAP_MB` to change it. Your other `NODE_OPTIONS` flags stay, and a heap that you set there wins over the default.
- **File reads in gain.** `engraph gain --reads` shows the count and tokens of the files that Claude Code read, the reads of a range that the session read before, and the reads of a new range of a file that it read before. The post-read hook records each read in a detached child process, so it returns in approximately 10 ms. Reads do not count as savings (schema v17).
- **Index runs in gain.** `engraph gain --index` shows one row for each type of index run (`auto`, `if_changed`, `workspace`, or the driver): the runs that produced SCIP, their total and mean time, the SCIP bytes, and the runs that did nothing. Index runs do not count as savings.
- **Go tests in the Bazel Go pass.** `engraph index --bazel-symbols --go-tests` lets scip-go index `_test.go` files in the Bazel Go pass, which skips them by default so that a module with unresolved test-only dependencies keeps its library symbols. `--if-changed` repeats the flag (schema v16).
- **Go build tags.** `engraph index --go-tags <a,b>` gives scip-go build tags, so the files behind `//go:build` lines that need them are in the code graph. It works for the Go driver and the Bazel Go pass, keeps the other flags in your `GOFLAGS`, and `--if-changed` repeats the tags of the recorded run. Schema v15 records them.
- **Go workspaces.** A directory with a `go.work` file is a Go project, with or without its own `go.mod`. One scip-go run indexes every module that the `go.work` lists, so `engraph index` and `--recursive` do not index them one at a time. A Go module that the `go.work` does not list is still its own project.
- **Discovery obeys ignore files.** `engraph index --workspace` and `--recursive` skip the directories that `.gitignore` (inside a git repo), `.ignore`, `.git/info/exclude`, or the global git excludes name — the same rules as `git ls-files --exclude-standard`. An ignored directory that is its own git repo is still found, and the parent's rules do not apply inside it. Both modes also skip hidden and build/dependency directories by name.
- **Discovery flags.** `--max-depth <n>` (default 16, with `--recursive`) limits how deep discovery goes. `--include <glob>` and `--exclude <glob>` (repeatable, with either mode) filter the discovered projects by their path below the workspace root: `*` stays within one level, `**` crosses levels, `.` is the root, and a glob matches only the path it names. When both match a project, `--exclude` wins with a warning.
- **The dry run explains discovery.** `engraph index --dry-run` with `--workspace` or `--recursive` lists each directory that explains the result, with its cause: projects with their languages, workspace members with the project that covers them, Bazel roots, ignored directories, directories beyond `--max-depth`, and projects the filter globs dropped.
- **Per-language workspace member rules.** A nested project is skipped only when the project above it really indexes it: a Cargo crate under a `[workspace]`, a TypeScript package that `pnpm-workspace.yaml` or yarn `workspaces` (with a `yarn.lock`) lists, and nested Python and Java projects. A Go module below another Go module is now always its own project, and so are a package of an npm-only workspace, a crate that declares its own `[workspace]`, and a nested git repo.
- **scip-typescript indexes workspaces.** In a pnpm or yarn workspace, the driver passes `--pnpm-workspaces` / `--yarn-workspaces` plus the root, so the workspace packages and the root are indexed in one run. If pnpm or yarn is not installed, the run falls back to the root alone, with a warning, and each package is indexed as its own project.
- **Background index refresh.** For a repo that you indexed before, the SessionStart hook starts `engraph index --if-changed` in the background, in any checkout of the repo. In the base checkout, this run indexes again only the subtrees that changed since their last index, and it repeats how you indexed each subtree. In another worktree, it updates the overlay of that worktree, and it does nothing when the overlay is current. It also removes the overlays of worktrees that `git worktree list` no longer shows. Set `ENGRAPH_AUTO_INDEX=0` to stop it.
- **Index lock.** One OS file lock per project prevents two index runs at the same time. An explicit run waits for the lock, and a background refresh does not run.
- **Branch-aware code graph.** Each index records the commit that it indexed. When the graph is behind the checkout, `engraph subgraph` shows a note: in the base checkout when the base is stale, and in another worktree when its overlay is stale.
- **One index for a monorepo.** `engraph index <subdir>` and `--workspace` put each sub-project into the index of its repo. A sub-project run replaces only the symbols that it can make, and it keeps the symbols of other sub-projects and languages.
- **Removal of stale symbols.** An index run removes the symbols that are no longer in the source. Use `--no-gc` to keep them.
- **Qualified lookups.** `engraph subgraph` and the grep redirect accept `Config::new`, `Config#new`, and `Config.new`. A module path such as `config::Config::new` also finds its symbol.
- **Call lines in "Called by".** `engraph subgraph` shows each caller one time, with the line numbers of its calls.
- **Session digests.** Each ingest makes a digest of each session: the user prompts and the last reply of each turn, word for word. The SessionStart brief shows the last session, and `engraph resume` shows its full digest.
- **Messages stored as written.** Ingest does not compress messages. Compression saved no tokens in recall, and it damaged the compaction summaries.
- **Recall previews at the match.** A recall result shows the text around the match, not the start of the message.
- **Codex support.** engraph ingests Codex rollout transcripts. `engraph hook session-start --client codex` gives the brief to Codex, and the install scripts set up the Codex `SessionStart` and `Stop` hooks.
- **Savings by source.** `engraph gain` shows the saved tokens for each source: commands, code graph, and memory. The itemized table includes all savings, so its total agrees with the summary.
- **Project key backfill.** engraph stores each session under the main worktree of its repo, so recall and the brief in one worktree find the sessions of the others. `engraph backfill-project-keys` rewrites the rows that older versions stored under another path.
- **engraph-refresh skill.** This Claude Code skill updates the embeddings after a session, and it indexes the code again when you ask. The install scripts can install it.
- **Repeated log lines collapse.** For tests, builds, lints, installs, and logs, `engraph run` keeps the first of the lines that differ only in their timestamp and adds a count. It also collapses 3 or more identical lines in a sequence. File reads, diffs, searches, and listings do not change.
- **Launcher commands get their filter.** Commands that start with `uv run`, `npx`, `python -m`, or `pnpm exec` get the filter of the command that they start. `pnpm test` and `yarn test` use the `npm test` filter.

## Bugs

- The pre-bash hook joined the lines of a multi-line command into one command: `git status` and `git log -n 5` on two lines ran as `git status git log -n 5`.
- The pre-bash hook dropped a comment from a command that it rewrote, so text after the comment ran: `git log -n 5 # head | less` piped into `less`.
- The `cmd_rewrite` and `grep_redirect` events had no session, because the hooks read `CLAUDE_SESSION_ID`, which Claude Code does not set for hooks. They now read the session from the hook input.
- The install scripts added the `@engraph.md` import to a `CLAUDE.md` that imports `@engraph-embeddings.md`, so both guidance files loaded. They now keep the embeddings import.
- The install commands in `AGENTS.md` built engraph without the `embeddings` feature, so an update removed `engraph recall --hybrid`.
- Two hooks that ran at the same time could make the same project scope two times, and scoped recall then showed a result more than one time. Schema v22 merges the duplicates and permits one active scope for each project.
- If the write of the index state failed, the project looked as if it was never indexed. The old state now stays.
- Ingest could fail when another engraph process wrote to the database at the same time.
- `engraph run` exited with 255 when a signal stopped the command. It now exits with 128 plus the signal number, as a shell does.
- `engraph run` panicked when the reader of its output closed the pipe, for example `engraph run git log | head`.
- engraph panicked when `HOME` was not set. It now shows an error.
- A SCIP load failed with `FOREIGN KEY constraint failed` when a document did not list one of its definitions in its symbols, for example a definition with no `SymbolInformation`, or a Go package that a later document lists.
- A symbol that several files define, such as a Go package, got the location of the last document that the indexer wrote, so it could differ between machines. It now gets the first defining file by path and the first definition in that file.
- `--go-tags` replaced the `GOFLAGS` that you saved with `go env -w`. It now reads `go env GOFLAGS`.
- A `go.work` that listed a module by absolute path did not make it a workspace member when discovery started from a relative path, so `--recursive` indexed the module two times.
- `docs/examples/scip-go-bazel-index.sh` and `scip-java-bazel-index.sh`, run by hand with a relative output path, wrote the index inside the repo. A relative repo path also broke the Java script. engraph passes absolute paths, so the Bazel symbol pass was not affected.
- A Go module below a `go.work` that does not list it got no symbols: Go builds nothing in such a module, and scip-go exited 0 with an empty index. Its scip-go run now sets `GOWORK=off`, in the Go driver and in the Bazel Go pass.
- A call from one Go module into another module of the same repo pointed at a placeholder, not at the definition, when scip-go could not tie the two modules together: a `go.work` member indexed alone, and each module of the Bazel Go pass. scip-go gave the reference the version `.`, and the definition had a different version. The loader now pins `.` to `0.0.0`, and the Go driver passes `--module-version 0.0.0` as the Bazel Go pass does. This changes every Go symbol id one time; the next index run of a Go repo replaces them.
- A git submodule got its gitdir (`<parent>/.git/modules/<name>`) as its project key, so engraph treated its checkout as a linked worktree: `engraph index --if-changed` and the SessionStart refresh skipped every submodule. A submodule now scopes to its own checkout.
- `engraph run` showed no output when the shell had to expand a word of the command (`~`, `$`, a glob, or braces). The hook does not wrap these commands now.
- When a command failed, 16 filters did not show its error text. They now add stderr when the exit code is not zero.
- Extractive ranking cut file names and versions such as `CLAUDE.md` and `v1.2.3` at the dot.
- The brevity pass changed the spaces around punctuation and removed identifiers with the name `a`.
- The `fd` filter showed each directory as an empty file name in a separate group.
- The embedding commands wrote a copy of the model (approximately 130 MB) into the current directory. All projects now use one cache: `ENGRAPH_EMBED_CACHE`, or the cache directory of the platform.
- On Windows, Bazel targets got absolute file paths, not paths relative to the repo.
- The `engraph gain --by-project` and `--by-session` tables lost their alignment when a path had more than 40 characters.
- The `rg` filter did not shorten a very long match line in a search of one file, for example a large compressed JSON file.
- A regex metacharacter did not stop the grep redirect for a pattern with a keyword, such as `fn foo\b`.
- `engraph index <subdir>` with a relative path made an empty index and then deleted all the symbols of the project.
- `engraph subgraph` could show siblings from a file with the same path in a different repo.
- The post-read hook did not add symbols for files that Claude Code read, because Read sends an absolute path.
- An index of a Gradle sub-project wrote incorrect paths for the sibling modules that scip-java compiled.
- Symbol names could keep SCIP descriptor characters (`Config#`), so `engraph subgraph Config` found nothing.
- A symbol that only a reference created kept an old, incorrect name after later index runs.
- Python graphs had no CALLS or REFERENCES relations, because scip-python sets no symbol kind.
- SCIP local symbols of different files used the same row, so each file wrote over the others.
- A relation could start at the wrong function: decorators and module-level Python code went to the function above them. Module-level TypeScript code now goes to its file.
- The Bazel symbol pass said "no targets" for languages that had targets, and it told you to set a command for languages that had none. Each language now shows its target count and the environment variable that indexes it.
- When an indexer wrote its error to stdout and not to stderr, the failure message was empty. This applies to driver runs, `bazel query`, and each scip-go module.
- A failure of the Bazel symbol pass showed only its first line, without the cause.
- The hook did not wrap `./gradlew`, and for other path commands it removed the path. `./gradlew` and `/usr/bin/git` now stay as you typed them.
- Color codes in command output stopped the filters that look for line prefixes, for example in `vitest` output.
- Progress bars and other text that the terminal wrote over stayed in the output as joined fragments. Terminal hyperlinks also stayed in the output.
- File reads replaced identical adjacent lines with a marker, so data rows were lost.
- The last-resort name of a SCIP symbol could split inside a generic type.
