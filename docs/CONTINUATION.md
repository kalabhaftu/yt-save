# Yt Save continuation handoff

## Resume

Read AGENTS.md, the ignored local prompt.txt, the active Codex goal, and docs/FEATURE_MATRIX.md. Keep prompt.txt local and ignored. The goal remains active until the full brief and Windows acceptance requirements are met.

### Exact saved Codex goal

> Build and ship a production-grade native Rust Windows video/audio downloader in the current Yt Save workspace, following the user's attached master prompt. Support multiple sites through yt-dlp (not YouTube-only), include yt-dlp-ejs and an available JavaScript runtime such as Deno, manage FFmpeg/FFprobe and dependencies, provide a polished Slint/Tokio/SQLite desktop app, package x64 Windows installers, create a transparent app icon, initialize and commit the Git repository, and create/publish a public GitHub repository using the authenticated gh account. Re-read the attached prompt and this goal after compaction.

The root `prompt.txt` is the user's full local master brief. It is deliberately ignored by Git and must remain local and uncommitted, as required by `AGENTS.md`. Its current location is `C:\Users\SlimShady\Documents\Projects\Yt Save\prompt.txt`; check that it remains available and ignored before proceeding. This handoff summarizes the brief but does not replace it. The prompt has 36 sections covering architecture, yt-dlp and binaries, download modes and queue, playlists/channels, cookies, clipboard/tray, library/history, preferences, updates, Windows packaging, GitHub workflows, tests, verification, licenses, and a strict definition of done.

## Current state

The public repository is https://github.com/kalabhaftu/yt-save. The checkout is on main. The preceding pushed snapshot was e2b153b. Inspect git status and the current diff before editing or committing. Preserve user files, downloads, application data and build outputs.

The native Windows app uses Slint, Tokio and SQLite. It supports yt-dlp extractors across sites, bundles verified yt-dlp, Deno, FFmpeg and FFprobe, and uses explicit URL-scoped WebView2 sign-in with a DPAPI cookie vault. The approved transparent icon is in assets/yt-save.png and assets/yt-save.ico.

## Implemented work

- Time ranges for individual video/audio downloads use validated millisecond precision seconds, saved in presets and job snapshots. The engine requires FFmpeg, passes a structured yt-dlp section argument, and adds a range suffix to the filename. Playlist entries and sidecar-only modes reject ranges.
- Portable configuration exports a versioned JSON subset of preferences. Import validates and stages the configuration for startup. It excludes machine paths, output templates, named presets, cookies, clipboard consent, subscriptions and queue/history.
- Library notes and tags are editable, searchable and included in history CSV export.
- Copy info copies bounded display metadata. Buttons support keyboard focus and activation. The engine bounds stalled socket reads.
- Named presets retain media and site folder choices. Applying a preset updates UI state immediately and uses per-setting ordering for persistence.
- SQLite backup/restore, site folders, collision policies, media ID duplicate detection, output templates and video codec/container preferences were implemented in preceding slices. See the feature matrix for evidence and limits.

- Opt-in metadata embedding uses yt-dlp and FFmpeg, with source URL/description disclosure. Sidecar-only jobs ignore the preference. Windows destination preflight checks available space using reported item sizes and processing reserves. Unknown sizes receive a minimum-reserve check. Drive disappearance during an active download still requires recovery work.

## Latest recovery and diagnostics slice

- Integrated playlist snapshot comparisons in subscription checks, bounded smart retry classification and disk-full pauses, local transcript preview clips, and an exportable diagnostics report.
- Release suite passed with 292 passed and 1 ignored; release Clippy passed. Snapshot API cleanup occurred during compilation, and the subsequent Clippy run checked the final registered code.
- Windows playback, live error recovery and interactive export remain unverified. Diagnostics exclude raw log lines. Playlist history retains at most 20 versions of 10,000 entries each.

## Current development slice

- Added queue health sampling, audio artwork embedding, an advisory preflight panel, named download sessions, and local metadata editing through a new verified copy.
- Session membership is assigned explicitly to unassigned queued jobs. Preflight does not infer final filenames or playlist duplicates. Local tag edits require a filesystem supporting hard links.
- Playlist snapshot and smart retry modules are being developed separately and require integration and verification before they are considered implemented.
- Windows UI, live downloads, and installer acceptance remain pending. See FEATURE_MATRIX.md for limitations.

## Latest implementation

- Quiet mode caps newly started jobs at one concurrent transfer and 500 KB/s per job during an optional daily window. It suppresses clipboard popups and completion sound/notification.
- Opt-in clipboard media history is stored in a separate local SQLite file, excluded from ordinary backups. Inbox supports selecting links for batch queueing and clearing history.
- Website intent rules can be edited in Inbox. Analyze supports audio defaults and saving links to Inbox. Explicit review from Inbox bypasses the save-to-inbox rule.
- Queue transfer estimates use observed throughput and known sizes, and omit processing time.

- The local download inbox saves HTTP(S) links for review. It rejects embedded credentials and caps saved links at 500. Query strings may contain sensitive tokens, so the database should remain private.
- Automatic video selection supports strict, lower-resolution and lower-then-best policies. It reports deviations and the selected format. Explicit format IDs retain precedence.
- Optional Windows battery scheduling pauses at or below a configured threshold and resumes policy-paused jobs when conditions permit. Unknown power status holds work when enabled.
- Bandwidth profiles set per-job caps for new downloads. Custom speeds use the existing bounded choices.

- Library conversion creates a new MP3, FLAC, Opus, WAV, MP4 or WebM file using bundled FFmpeg. It supports cancellation and bounded diagnostics. Encoder availability and Windows dialog behavior still need acceptance.
- A read-only partial-file inspector reports bounded scans and possible queue associations. It never deletes files.
- Clipboard quiet hours suppress floating popups while preserving in-app review. Optional after-queue notification, folder opening and Windows sound actions run after a successful queue drains.
- Subscription details include last success, pending and failed counts, destination and bounded local-file checks. Network paths and excess entries are reported as unchecked.
- The release workflow generates a CycloneDX inventory, runtime hashes, installer checksums and notices. A tagged release must verify the publishing path.

- Conditional scheduling supports a minimum free-space threshold, Windows network cost and preferred profile restrictions, and daily concurrency and per-job bandwidth limits. Policy-paused jobs resume when conditions recover during the same app session. Network profile preferences remain machine-local.

- Chapter splitting stores verified chapter paths in an isolated per-job, per-attempt folder. yt-dlp retains the original media.
- Subscriptions can reference a named download preset. Referenced presets cannot be deleted until the subscription changes its selection. Optional pending-review retention marks older entries ignored while retaining archive keys and local files.
- A daily local-time queue window restricts new job starts. Overnight windows work and active jobs may finish outside the window.
- Video subtitle embedding uses the selected languages, format and automatic-caption preference. FFprobe checks for at least one embedded subtitle stream. Subtitle preferences persist and transfer with portable settings.
- Library transcript preview, search and TXT export read existing local SRT/VTT files. Embedded-only captions are not extracted.
- Library Verify runs the bundled FFprobe against local audio and video with a bounded timeout and output size. It reports streams and container properties, without validating every frame or a remote checksum.
- Library Trim creates a new stream-copy output through bundled FFmpeg. It supports cancellation and preserves the source. Cuts may align to keyframes.
- Updated Rust dependencies address the previously reported vulnerabilities. The Windows-target cargo-deny advisory check passes with maintenance and yanked-package warnings. License and source checks pass. These warnings remain visible in CI.

## Verification and next work

The latest release suite passed with 279 passed and 1 ignored live-network test. Release Clippy passed. A final Inbox review override was added during compilation and checked by Clippy. Main CI and the security audit passed for 6b4572a. A separate Dependabot pull request exposed a Windows HSTRING compatibility issue, corrected with loss-tolerant conversion. Windows interaction remains unverified for the new controls.

The latest release suite passed with 271 passed, 0 failed and 1 ignored live-network test. Release Clippy passed. A final change copied the fallback setting into all enqueue paths after the release suite started, and Clippy checked that change. Battery hardware behavior, live fallback selection and inbox interaction still need Windows acceptance. GitHub CI and the security audit passed for dc01d74.

The current release suite passed with 263 passed, 0 failed and 1 ignored live-network test. All 14 Python tests and release Clippy passed. The preceding pushed commit 19720a3 passed GitHub CI and the security audit. Windows interactive conversion, queue actions and subscription dashboard acceptance remain pending.

The release suite passed with 255 passed, 0 failed and 1 ignored live-network test. Release Clippy passed. The build used release-profile overrides LTO=false and codegen-units=16 after the default thin-LTO build ran out of memory. Formatting, Windows-target cargo-deny advisories, and license/source checks passed. The advisory check reported maintenance and yanked-package warnings. GitHub CI and security audit passed for 4bc8ef1. Windows UI, live chapter and subtitle downloads, keyboard navigation, clipboard, installer upgrade and signing acceptance remain open.

Continue against the full master brief. Priorities include local conversion tools, remaining Windows runtime acceptance, installer upgrade and signing, and release metadata. Update the feature matrix with evidence. Preserve prompt.txt and avoid broad build-output cleanup.

## Latest implementation slice

- Queue rules apply to newly queued jobs. They match mode, host, playlist state and known size, then supply destination, schedule or per-host concurrency limits. Explicit choices take precedence.
- Batch preview analyzes links and supports filtering and selection before queueing. Estimates can be unknown and cached metadata expires after five minutes.
- Storage profiles use absolute path roots and free-space thresholds. Unavailable destinations can hold or fail new jobs. Matching is lexical and does not identify hardware or resolve symlinks.
- Completion checks local output size and media properties with bounded FFprobe calls. Verification results persist in item details independently of download completion. Files are retained when verification fails or is inconclusive. No trusted remote digest is assumed.
- Post-processing labels follow recognized yt-dlp progress events. Unknown processors use a generic label.
- The in-app command palette searches a fixed navigation catalog. Its default Ctrl+K shortcut is configurable in Inbox with validation for reserved shortcuts.
- Release suite passed with 308 passed and 1 ignored. Formatting and release Clippy passed. The Inbox scrolling change was made during compilation and checked by the subsequent release Clippy run. Windows UI, live download and disconnected-drive acceptance remain open. Record GitHub results when available.

## Next implementation slice

- Named recipes and new downloads now include normal or high queue priority. Existing recipes default to normal.
- The subscription dashboard shows the last successful title and a destination from queued work when no completed destination exists.
- Queue estimates can include observed post-processing durations after five successful samples per mode. Unknown sizes, insufficient history and paused or scheduled work suppress the combined estimate. Ranges are approximate and concurrency can change completion time.
- Searchable Settings groups existing controls and is available from the sidebar and command palette. Search matches contiguous section keywords.
- Release suite passed with 312 passed and 1 ignored. Release Clippy and formatting passed. GitHub CI and security audit passed for 93bde2e. The latest Settings interaction and live timing estimates still need Windows acceptance.

## Current workflow and recovery slice

- Daily queue windows can optionally pause active jobs outside the window and resume policy-paused jobs when the window reopens during the same app session. Partial files are retained.
- Workflow settings keep nonempty output checks mandatory and optionally run FFprobe and calculate a local SHA-256 fingerprint. Fingerprints are local evidence and do not authenticate remote media. Completion notification preference also applies to after-queue notifications.
- The update helper records installer exit results for the next app launch, including MSI restart requirements and unchanged installed versions. Interactive installer and restart acceptance remains pending.
- High contrast and reduced motion preferences affect app-owned surfaces and queue progress animation. Standard Slint widgets may retain internal animations. Workflow preferences are included in portable configuration exports.

## Library and desktop integration

- Library favorites and named collections reference completed downloads without moving files. Grouping supports source, playlist and file type. Collection names reserve the All collections filter label.
- Session notes and tags are stored locally and can be searched in the Sessions panel. Deleting a session removes its annotations and retains downloads.
- Queue and session actions support keyboard focus and accessible labels. Windows screen-reader and interaction acceptance remains pending.
- After-queue exit is opt-in and rechecks outstanding downloads and playlist checks under the dispatch gate before orderly shutdown. System sleep and shutdown are not enabled.
- Windows startup registration is opt-in through the current user's Run key. Normal, minimized and tray presentation are available. A missing shell falls back to a minimized window. Conflicting registry entries are left unchanged.
- Relaunching the app signals the running instance to restore its window, including when tray registration fails. Startup entries belonging to another executable require manual repair.
- Installer cleanup removes only the matching startup command. The MSI uses a best-effort VBScript custom action, which WiX 5 warns is deprecated. Alternate elevation credentials can target a different user's registry.
- Active storage monitoring checks destination availability and reserve thresholds with bounded, rotating probes. Two confirmed failures pause work. Only pauses owned by the current app session are automatically resumed after a successful check and when other policies permit. Worker-reported disk-full pauses still require manual retry.
- WiX 5.0.2 compiled an isolated fixture MSI. No installer was executed for this slice.
- The combined release suite passed with 326 passed and 1 ignored. Release Clippy and formatting passed. The latest pause-ownership and Library layout changes were included.

## Appearance, storage recovery and runtime updates

- Appearance supports dark and light modes and four accent colors. Preferences persist in SQLite, with high contrast taking precedence.
- Storage-owned pauses persist across restarts. Automatic recovery checks the saved preflight requirement and current storage reserves. Unknown engine disk-full failures require manual resume.
- The dependency panel can install a verified official Deno update in a per-user version directory. Restart to activate it. The packaged runtime is preserved. Live update and Windows UI acceptance remain pending.
- Library collections support searchable notes and tags with explicit saving.
- After-queue sleep and shutdown remain unintegrated. An experimental helper exists in app/power_action.rs and must not be enabled until all active operations are tracked and the final idle check is protected against new work.
- Formatting, release tests (333 passed, 1 ignored) and release Clippy passed for the integrated changes. The unregistered power_action and operation_gate helpers are preparatory work and were not compiled or exercised.
- Operation gate integration must cover background work before any power action is exposed. See the helper APIs and the lifecycle notes above.

## After-queue power actions and operation tracking

- Opt-in Sleep and Shutdown require confirmation for each completed queue and a cancellable 30-second countdown. New tracked work invalidates the countdown. The controller rechecks persisted queue state and settings before requesting a non-forced Windows action.
- Windows may accept shutdown asynchronously. If it is canceled in Windows, the user must acknowledge cancellation in Yt Save before work resumes. The app cannot cancel an already submitted Windows shutdown. Power actions take precedence over Exit app.
- Operation guards cover queue workers and mutations, subscription checks, media inspection and tools, updates, backups, configuration, and sign-in. Power actions have not been executed in acceptance testing.

## Channel subscriptions

- Subscribe to a supported creator URL by selecting Channel after analysis. Channels use the same scheduling, per-subscription download presets, pending-review retention and archive as playlists. Existing subscriptions default to Playlist.
- Source type is stored atomically with new channel subscriptions. Extractor compatibility and interactive Windows behavior remain unverified.
- Subscription auto-queue now applies the same enabled playlist queue rules as manually selected entries, including schedule and per-host limits. Named preset destinations retain precedence.

## Playlist organization preference

- Separate playlist folders can be disabled in Settings or New Download. Queue records preserve the choice across retries and restarts. Subscription jobs use their resolved folder without adding a second playlist prefix.
- Release verification for this slice is in progress.

## Playlist numbering and concurrency

- Selected playlist entries support a per-group concurrency cap of 1–8 or the global limit. SQLite checks group, host and global eligibility when claiming work. A stopped process may still be finishing bookkeeping when a resumed job starts.
- Preserve source numbering or choose a custom output starting index. Source indexes used for yt-dlp selection remain unchanged. Custom numbering prefixes filenames when the template has no playlist-index token.
- Release tests passed with 346 passed and 1 ignored. The final default-template adjustment was included in the build; release Clippy passed.
