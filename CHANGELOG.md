# Changelog

## 0.2.0 (2026-12-27)

### Added

- **Cookies.** Age-restricted, private and members-only videos can be resolved with the user's own YouTube login, taken from a browser (`ytpipe_set_cookies_from_browser`, same format as yt-dlp's `--cookies-from-browser`) or a Netscape cookies.txt file (`ytpipe_set_cookies_file`). Also `ytpipe_clear_cookies` and `ytpipe_check_cookies`.
- The login is only used after YouTube refuses an anonymous request. All other videos are resolved exactly as before.
- Private playlists, including Liked videos (`list=LL`) and Watch later (`list=WL`), when cookies are set up.
- `ytpipe_last_error`: a readable reason why a video could not be resolved.
- `ytpipe_set_cache_dir`: where to keep the prepared player script between runs.
- An embedded JavaScript engine (QuickJS-ng) running yt-dlp's solver, used only for videos that need cookies.

### Changed

- An age-restricted video is reported after the first refusal instead of trying every app client.
- Building now also compiles C code, and needs Visual Studio 2022 17.5 or newer.

### Known limits

- Chrome, Edge and other recent Chromium browsers on Windows usually don't let other programs read their cookies. Use Firefox or a cookies.txt file.

## 0.1.0

- First version: resolving, streaming, search, playlists, mixes and channels.
