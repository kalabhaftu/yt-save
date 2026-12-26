# Yt Save — Continuation Handoff

Updated: 2026-12-20

## Resume instructions

When continuing this project, read this file, the active Codex goal, the root `prompt.txt`, and `AGENTS.md` before changing code. The goal is **active**, not complete. Keep implementing the master brief and do not mark it complete until its requirements have been audited against current code and Windows runtime/install evidence.

### Exact saved Codex goal

> Build and ship a production-grade native Rust Windows video/audio downloader in the current Yt Save workspace, following the user's attached master prompt. Support multiple sites through yt-dlp (not YouTube-only), include yt-dlp-ejs and an available JavaScript runtime such as Deno, manage FFmpeg/FFprobe and dependencies, provide a polished Slint/Tokio/SQLite desktop app, package x64 Windows installers, create a transparent app icon, initialize and commit the Git repository, and create/publish a public GitHub repository using the authenticated gh account. Re-read the attached prompt and this goal after compaction.

The root `prompt.txt` is the user's full local master brief. It is deliberately ignored by Git and must remain local and uncommitted, as required by `AGENTS.md`. Its current location is `C:\Users\SlimShady\Documents\Projects\Yt Save\prompt.txt`; check that it remains available and ignored before proceeding. This handoff summarizes the brief but does not replace it. The prompt has 36 sections covering architecture, yt-dlp and binaries, download modes and queue, playlists/channels, cookies, clipboard/tray, library/history, preferences, updates, Windows packaging, GitHub workflows, tests, verification, licenses, and a strict definition of done.

## Product and repository

- Product: **Yt Save**, native Rust desktop app for Windows 10/11 x64.
- UI/runtime/storage: Slint, Tokio, SQLite.
- Download support: accept HTTP(S) media, playlist, and channel links supported by yt-dlp; do not impose a YouTube-only host allowlist or promise every site works.
- Dependencies: pinned official yt-dlp Windows standalone (bundled yt-dlp-ejs), explicitly located Deno runtime, and verified FFmpeg/FFprobe, described in `dependencies.json` and `docs/dependencies.md`.
- Sign-in: explicit compact private WebView2 flow; HTTPS-only, URL-scoped cookie export, DPAPI vault, short-lived plaintext jar, cleanup on exit; never read another browser's cookie store or log cookie values.
- Public GitHub repository: <https://github.com/kalabhaftu/yt-save> (default branch `main`). The existing source repository is public. The current checkout is on `main`, tracking `origin/main` at pushed commit `0ceaa7b` (`Add safe filename templates and output checks`). The SQLite backup/restore, site folders, nested output patterns, and collision policy source and documentation changes are uncommitted and still need focused release verification, review, commit, and push. Root `prompt.txt` remains ignored and must stay untracked and uncommitted.
- The selected user-approved icon is the simple black/white download glyph; transparent PNG/ICO assets are `assets/yt-save.png` and `assets/yt-save.ico`.

## Work in the current working tree

The current working tree is based on pushed commit `0ceaa7b`. The SQLite backup/restore and site-folder organization slices are uncommitted:

- Modified `Cargo.toml`, `README.md`, `crates/yt-save/src/app.rs`, `crates/yt-save/src/app/tests/url_download_parsing.rs`, `crates/yt-save/src/persistence.rs`, `crates/yt-save/src/persistence/settings.rs`, `crates/yt-save/src/persistence/tests/mod.rs`, `crates/yt-save/src/persistence/tests/settings.rs`, `crates/yt-save/ui/main.slint`, `docs/CONTINUATION.md`, `docs/FEATURE_MATRIX.md`, and `docs/architecture.md`.
- New `crates/yt-save/src/app/backup.rs`, `crates/yt-save/src/app/organization.rs`, `crates/yt-save/src/persistence/backup.rs`, and `crates/yt-save/src/persistence/tests/backup.rs`.

Export uses SQLite's online backup API, runs `quick_check`, and publishes without replacing an existing file. Restore stages a copy under app-owned data, validates it read-only with `quick_check`, required Yt Save tables/columns, and `foreign_key_check`, then applies it before opening the normal store on the next startup. It retains the old database as a rollback snapshot and uses a journal/confirmation marker to recover interrupted or invalid restores. Canceling a pending restore preserves the staged file under a `cancelled-*.sqlite3` name. Export and restore exclude the separate DPAPI-protected cookie vault. Saved absolute paths are retained without remapping and may need user attention after restoring on another machine. `git status --ignored --short prompt.txt` reports `!! prompt.txt`; keep it ignored and uncommitted. Do not reset or discard these changes, user files, or application data.

The Settings UI also has an optional default-off site-folder rule. For new single, batch, selected-playlist, and subscription items it uses the normalized URL hostname, sanitized as one Windows-safe path component with scheme and port omitted. If media-type organization is enabled, `Music` or `Videos` is placed below the hostname folder. The resolved destination is saved on each job and stays fixed through retry and database reopen; changing the rule does not move existing jobs or files. Release tests cover hostname/path composition, setting defaults and persistence, batch paths, and saved-path stability through settings changes, retry, and reopen. Runtime acceptance for playlist/subscription paths is still pending.

- Playlist subscription auto-queue is an explicit per-subscription option, off by default. Newly discovered available entries can be inserted atomically with archive state when opted in; failures roll back the check and queue transaction. Subscription jobs use a sanitized, subscription-specific folder.
- Subscription queueing uses the current form presets, and changing the form settings persists them independently from existing jobs. Retry/resume/recovery retain each job's saved options.
- Orderly shutdown serializes queue additions, pauses active work, and waits for in-flight playlist checks before the process exits.
- `main.rs` initializes bounded rotating application/error logs under the per-user app-data `logs` directory, records startup/shutdown/panic information, and has a stderr fallback. `docs/diagnostics.md` documents the location and privacy limits. Recent engine/playlist/batch failures have privacy-safe tracing events.
- This slice makes a later log-file write or flush failure switch the logger to stderr and emit a privacy-safe error-kind notice. It does not claim Windows runtime acceptance.
- This slice adds post-download output checks: reported output must be a regular non-empty file; JSON metadata must be a bounded JSON object; thumbnail output must have a recognized image signature; if packaged FFprobe is available, media output is checked for the requested audio/video streams with a 30-second validation bound. Deno/EJS-related yt-dlp failures now produce actionable, sanitized messages.
- Safe filename templates are wired into the Settings UI, SQLite settings, queued record snapshots, and yt-dlp output mapping. Supported placeholders are allowlisted; templates allow safe relative folder components and reject traversal, Windows device names, and raw yt-dlp expressions; `{ext}` must be final and preceded by a period. Existing queue jobs keep their saved template. The default preserves playlist subfolders and appends the media extension when `{ext}` is omitted. Windows filename behavior remains unverified.
- `set_download_presets` again persists the speed limit together with the other current defaults, with a per-setting `updated_at` guard so an older snapshot cannot replace a newer value. A regression assertion was added for fresh preset saves; the release suite has not yet rerun against this change.
- Recurring schedules gained focused tests for next-run snapshots/unique run IDs and isolated per-run output folders. These are fixture/code-path checks only; the Windows timer/UI flow remains unverified.
- The yt-dlp download command now explicitly uses `--no-overwrites` while retaining `--continue`, protecting completed outputs and related files from accidental replacement.
- The current slice implements SQLite-only backup export and staged restore from Settings. Export writes a consistent snapshot and refuses to overwrite a destination. Restore validates `quick_check`, required application schema, and foreign-key consistency before staging; next startup applies it with rollback and crash recovery. Canceling preserves the staged database. Cookies are excluded, and saved absolute paths are not rewritten.
- The current slice adds site-folder grouping, default off, using a sanitized normalized URL hostname for new queue destinations. It is wired into single, batch, selected-playlist, and subscription queueing. Media-type folders can be nested below the host component; each new job snapshots its resolved path for retry/reopen. The release suite passed for these changes. Named presets retain validated output patterns. Optional duplicate detection compares extractor-scoped IDs and output variants with active jobs and existing archived files; records without reliable IDs cannot be matched. Output patterns also support safe relative subfolders such as `{creator}/{year}/{title} [{id}]`. Collision policies Preserve, Replace, and Separate copy are stored with each job. Preserve is the default, Replace allows overwrite without continuation, and Separate copy adds the job UUID to the filename and permits continuation.
- Large mixed modules were split along actual responsibilities: tray/shutdown, cookie sign-in, clipboard popup/listener; persistence downloads, settings, subscriptions; persistence tests split into queue/download, settings, and subscriptions. App tests were moved into feature-focused files. `docs/architecture.md` records the module boundaries.
- The app module split was justified by source structure: `app.rs` previously had a multi-thousand-line `run()` wiring unrelated features, while persistence mixed schema, settings, subscription, and queue operations. This is an engineering decision based on coupling and reviewability, not a response made merely to agree with a comment about file size.
- At the pushed snapshot, `app.rs` is about 7,162 lines and `persistence.rs` about 739 lines; the app's view wiring is still large and deserves further measured decomposition. The main reason to split was the roughly four-thousand-line `run()` and unrelated workflow ownership, not a rule that any file over a certain line count must split.
- README, changelog, feature matrix, architecture, and diagnostics docs were updated with the corresponding behavior and limits.
- The user wants implementation work prioritized over optional monitoring/CI work and prefers only the smallest useful verification pass, with focused checks delegated when agents are available. They explicitly authorized helper agents. Keep the code and feature matrix honest; don't claim a full app is done from a compile pass.
- No deletion or project-removal script was made. The user mentioned possibly deleting the project later, then asked to preserve and push the current state; the checkout, `target`, and dependency artifacts remain in place.

## Verification evidence and limits

- The prior rough code-only completion estimate was about **65%**. It is an engineering estimate, not a measured metric; the app remains incomplete, and runtime acceptance is a separate gap.
- `git diff --check` passed before commit.
- Scoped rustfmt checks passed for the persistence parent and app files during extraction. The prior full `cargo fmt --all --check` reported formatting in app/tray/app.rs at an earlier point; later app extraction ran scoped rustfmt.
- The final `cargo fmt --all --check` before push passed (exit 0).
- Before the current backup export edits, `cargo test --release --locked -p yt-save` compiled the prior source and reported **198 passed, 1 failed, 1 ignored**. The sole failure was a stale speed-cap expectation. After correcting that expectation, the focused release test `download_presets_round_trip_and_unknown_settings_fall_back_independently` passed (**1 passed, 0 failed**); the full suite was not repeated. These results do not verify the current backup export changes.
- A normal `cargo build --release --locked -p yt-save` completed successfully in **8m 10s** after the current source changes. `target/release/yt-save.exe` exists (30,655,488 bytes). The only warning was the existing unused `workspace.package.authors` field. No debug build was run; `target/debug` was absent, so no space was reclaimed by cleanup. Preserve `target/release` and the WiX tooling.
- No new runtime download, live sign-in, Windows UI, or installer acceptance was performed in this continuation. Do not claim those results.
- The current source passed `cargo test --release --locked -p yt-save --bin yt-save` with 221 passed, 0 failed, and 1 ignored. The ignored live YouTube test was not run. Backup/restore, site folders, output patterns, collision policy, named presets, and media archive have release test coverage. Windows UI and installer acceptance remain pending.
- `docs/FEATURE_MATRIX.md` is the current feature-by-feature evidence record. “Implemented, unverified” means exactly that; Windows runtime behavior and clean-system installer acceptance remain incomplete.

## Remaining work

Continue from evidence in the full prompt and feature matrix. At minimum:

1. Commit and push the current source/documentation slice to the existing public repository; never add `prompt.txt` to Git.
2. Dedicated skipped state is implemented. Live extractor identity consistency remains to be verified. Creator/year folders can be expressed with output patterns. Duplicate detection depends on stable extractor IDs and existing archived files. Recurring schedules and metadata/thumbnail workflows need Windows runtime acceptance.
3. Complete real Windows acceptance for WebView2 sign-in/cookie refresh and cleanup, non-YouTube extractors, video/audio/subtitle workflows, pause/resume/recovery, clipboard/tray behavior, DPI/focus, and both installers.
4. Audit dependency pins, signatures/digests, licenses/notices, installer scope/upgrade/uninstall behavior, logging/privacy, and preservation of user data against the master prompt.
5. Update the feature matrix only with evidence actually obtained.

Do not delete the project, `target/`, downloads, application data, dependency caches, installers, or other generated outputs as part of continuing this goal. No deletion or project-removal script was created in this continuation.

## Latest video and packaging changes

Video codec preferences and container remux choices are saved per job and preset. The release suite passed with 221 tests and one ignored live test. Skipped subscription entries become ignored in the subscription archive. Optional Authenticode signing is available in the Windows packaging script. PowerShell parsing passed. Signing with a real certificate and live remux compatibility remain unverified.
