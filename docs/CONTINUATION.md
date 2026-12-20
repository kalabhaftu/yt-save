# Yt Save — Continuation Handoff

Updated: 2026-12-05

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
- Public GitHub repository: <https://github.com/kalabhaftu/yt-save> (default branch `main`). The existing source repository is public. Latest pushed commit at the start of this resumed slice is `236e185` (`Add media type download organization`). Code and documentation edits from the current slice still need to be committed and pushed before treating the handoff as current.
- The selected user-approved icon is the simple black/white download glyph; transparent PNG/ICO assets are `assets/yt-save.png` and `assets/yt-save.ico`.

## Work in the current working tree

The current resumed slice is based on pushed commit `236e185`. Its changes are still in the working tree; inspect `git status` before continuing and preserve them. Do not reset or discard user files or application data.

- Playlist subscription auto-queue is an explicit per-subscription option, off by default. Newly discovered available entries can be inserted atomically with archive state when opted in; failures roll back the check and queue transaction. Subscription jobs use a sanitized, subscription-specific folder.
- Subscription queueing uses the current form presets, and changing the form settings persists them independently from existing jobs. Retry/resume/recovery retain each job's saved options.
- Orderly shutdown serializes queue additions, pauses active work, and waits for in-flight playlist checks before the process exits.
- `main.rs` initializes bounded rotating application/error logs under the per-user app-data `logs` directory, records startup/shutdown/panic information, and has a stderr fallback. `docs/diagnostics.md` documents the location and privacy limits. Recent engine/playlist/batch failures have privacy-safe tracing events.
- This slice makes a later log-file write or flush failure switch the logger to stderr and emit a privacy-safe error-kind notice. It does not claim Windows runtime acceptance.
- This slice adds post-download output checks: reported output must be a regular non-empty file; JSON metadata must be a bounded JSON object; thumbnail output must have a recognized image signature; if packaged FFprobe is available, media output is checked for the requested audio/video streams with a 30-second validation bound. Deno/EJS-related yt-dlp failures now produce actionable, sanitized messages.
- Safe filename templates are wired into the Settings UI, SQLite settings, queued record snapshots, and yt-dlp output mapping. Supported placeholders are allowlisted; templates reject path syntax and raw yt-dlp expressions; `{ext}` must be final and preceded by a period. Existing queue jobs keep their saved template. The default preserves playlist subfolders and appends the media extension when `{ext}` is omitted. Windows filename behavior remains unverified.
- `set_download_presets` again persists the speed limit together with the other current defaults, with a per-setting `updated_at` guard so an older snapshot cannot replace a newer value. A regression assertion was added for fresh preset saves; the release suite has not yet rerun against this change.
- Recurring schedules gained focused tests for next-run snapshots/unique run IDs and isolated per-run output folders. These are fixture/code-path checks only; the Windows timer/UI flow remains unverified.
- The yt-dlp download command now explicitly uses `--no-overwrites` while retaining `--continue`, protecting completed outputs and related files from accidental replacement.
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
- The updated `cargo test --release --locked -p yt-save` run compiled the current code and reported **198 passed, 1 failed, 1 ignored**. The only failure was an old assertion that expected a newer form save not to update its own speed cap. After correcting that expectation, the focused release test `download_presets_round_trip_and_unknown_settings_fall_back_independently` passed (**1 passed, 0 failed**). The full suite was not repeated; its ignored live test requires packaged Windows tools and YouTube access.
- A normal `cargo build --release --locked -p yt-save` completed successfully in **8m 10s** after the current source changes. `target/release/yt-save.exe` exists (30,655,488 bytes). The only warning was the existing unused `workspace.package.authors` field. No debug build was run; `target/debug` was absent, so no space was reclaimed by cleanup. Preserve `target/release` and the WiX tooling.
- No new runtime download, live sign-in, Windows UI, or installer acceptance was performed in this continuation. Do not claim those results.
- `docs/FEATURE_MATRIX.md` is the current feature-by-feature evidence record. “Implemented, unverified” means exactly that; Windows runtime behavior and clean-system installer acceptance remain incomplete.

## Remaining work

Continue from evidence in the full prompt and feature matrix. At minimum:

1. Commit and push the current source/documentation slice to the existing public repository; never add `prompt.txt` to Git.
2. Continue implementing missing product requirements rather than treating the current broad feature set as done. The next recommended code slice is safe SQLite backup/export and validated restore, with cookie vault data excluded. Creator/site/year folder sorting, per-preset folder rules, collision/duplicate policies, and broader organization options also remain incomplete; recurring schedules and metadata/thumbnail workflows need Windows runtime acceptance.
3. Complete real Windows acceptance for WebView2 sign-in/cookie refresh and cleanup, non-YouTube extractors, video/audio/subtitle workflows, pause/resume/recovery, clipboard/tray behavior, DPI/focus, and both installers.
4. Audit dependency pins, signatures/digests, licenses/notices, installer scope/upgrade/uninstall behavior, logging/privacy, and preservation of user data against the master prompt.
5. Update the feature matrix only with evidence actually obtained.

Do not delete the project, `target/`, downloads, application data, dependency caches, installers, or other generated outputs as part of continuing this goal. No deletion or project-removal script was created in this continuation.
