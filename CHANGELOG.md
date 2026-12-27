# Changelog

## 0.3.0 (unreleased)

### Added

- `ytpipe_search_page_ex`: search with a sort order (relevance, newest first, most viewed) and an upload date (today, this week, this month, this year). YouTube no longer sorts by date, so newest first merges its date filters, requested at the same time.
- `ytpipe_report_playback`: adds a video to the signed-in user's watch history and saves the position, with the reports YouTube's own player sends.

## 0.2.0 (2026-12-27)

### Added

- **Cookies.** Age-restricted, private and members-only videos can be resolved with the user's own YouTube login, taken from a browser (`ytpipe_set_cookies_from_browser`, same format as yt-dlp's `--cookies-from-browser`) or a Netscape cookies.txt file (`ytpipe_set_cookies_file`). Also `ytpipe_clear_cookies` and `ytpipe_check_cookies`.
- The login is only used after YouTube refuses an anonymous request. All other videos are resolved exactly as before.
- Private playlists, including Liked videos (`list=LL`) and Watch later (`list=WL`), when cookies are set up.
- `ytpipe_last_error`: a readable reason why a video could not be resolved.
- `ytpipe_set_cache_dir`: where to keep the prepared player script between runs.
- An embedded JavaScript engine (QuickJS-ng) running yt-dlp's solver, used only for videos that need cookies.

### Fixed

- When YouTube doubts a visitor ("Sign in to confirm you're not a bot") or rejects a link, a new visitor identity is requested. Before, the same one was used for up to 24 hours.
- The iPhone and Android VR clients are often given links that don't work, or only for about the first 1 MB. Their links are now checked at both ends, and the next best format or client is used instead.
- A client whose new link is rejected straight away is avoided for that video for a minute.

### Changed

- An age-restricted video is reported after the first refusal instead of trying every app client.
- Building now also compiles C code, and needs Visual Studio 2022 17.5 or newer.

### Known limits

- Chrome, Edge and other recent Chromium browsers on Windows usually don't let other programs read their cookies. Use Firefox or a cookies.txt file.

## 0.1.0

- First version: resolving, streaming, search, playlists, mixes and channels.
