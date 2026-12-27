# Yt Save continuation handoff

## Resume

Read AGENTS.md, the ignored local prompt.txt, the active Codex goal, and docs/FEATURE_MATRIX.md. Keep prompt.txt local and ignored. The goal remains active until the full brief and Windows acceptance requirements are met.

### Exact saved Codex goal

> Build and ship a production-grade native Rust Windows video/audio downloader in the current Yt Save workspace, following the user's attached master prompt. Support multiple sites through yt-dlp (not YouTube-only), include yt-dlp-ejs and an available JavaScript runtime such as Deno, manage FFmpeg/FFprobe and dependencies, provide a polished Slint/Tokio/SQLite desktop app, package x64 Windows installers, create a transparent app icon, initialize and commit the Git repository, and create/publish a public GitHub repository using the authenticated gh account. Re-read the attached prompt and this goal after compaction.

The root `prompt.txt` is the user's full local master brief. It is deliberately ignored by Git and must remain local and uncommitted, as required by `AGENTS.md`. Its current location is `C:\Users\SlimShady\Documents\Projects\Yt Save\prompt.txt`; check that it remains available and ignored before proceeding. This handoff summarizes the brief but does not replace it. The prompt has 36 sections covering architecture, yt-dlp and binaries, download modes and queue, playlists/channels, cookies, clipboard/tray, library/history, preferences, updates, Windows packaging, GitHub workflows, tests, verification, licenses, and a strict definition of done.

## Current state

The public repository is https://github.com/kalabhaftu/yt-save. The checkout is on main. At the preceding pushed snapshot HEAD and origin/main were 69426d2. Inspect git status and the current diff before editing or committing. Preserve user files, downloads, application data and build outputs.

The native Windows app uses Slint, Tokio and SQLite. It supports yt-dlp extractors across sites, bundles verified yt-dlp, Deno, FFmpeg and FFprobe, and uses explicit URL-scoped WebView2 sign-in with a DPAPI cookie vault. The approved transparent icon is in assets/yt-save.png and assets/yt-save.ico.

## Current uncommitted work

- Time ranges for individual video/audio downloads use validated millisecond precision seconds, saved in presets and job snapshots. The engine requires FFmpeg, passes a structured yt-dlp section argument, and adds a range suffix to the filename. Playlist entries and sidecar-only modes reject ranges.
- Portable configuration exports a versioned JSON subset of preferences. Import validates and stages the configuration for startup. It excludes machine paths, output templates, named presets, cookies, clipboard consent, subscriptions and queue/history.
- Library notes and tags are editable, searchable and included in history CSV export.
- Copy info copies bounded display metadata. Buttons support keyboard focus and activation. The engine bounds stalled socket reads.
- Named presets retain media and site folder choices. Applying a preset updates UI state immediately and uses per-setting ordering for persistence.
- SQLite backup/restore, site folders, collision policies, media ID duplicate detection, output templates and video codec/container preferences were implemented in preceding slices. See the feature matrix for evidence and limits.

- Opt-in metadata embedding uses yt-dlp and FFmpeg, with source URL/description disclosure. Sidecar-only jobs ignore the preference. Windows destination preflight checks available space using reported item sizes and processing reserves. Unknown sizes receive a minimum-reserve check. Drive disappearance during an active download still requires recovery work.

## Verification and next work

The current release suite passed with 232 passed, 0 failed and 1 ignored live-network test. The build used release-profile overrides LTO=false and codegen-units=16 after the default thin-LTO build ran out of memory. Source coverage includes range arguments, persistence, portable configuration validation and notes/tags. Windows UI, real site range downloads, keyboard navigation, clipboard, installer upgrade and signing acceptance remain open.

Continue against the full master brief. Priorities include channel rules and retention, media processing such as subtitle embedding and chapter splitting, conditional scheduling, and Windows runtime acceptance. Update the feature matrix with evidence. Preserve prompt.txt and avoid broad build-output cleanup.
