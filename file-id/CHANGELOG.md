# Changelog

## unreleased

- DEPS: upgrade `windows-sys` to 0.101
- FEATURE: support file ID lookups and the CLI on WASI Preview 1 and Preview 2
- CHANGE: raise MSRV to 1.91
- CHANGE: add `#[must_use]` annotations to `FileId` constructors
- FEATURE: add `get_file_id_no_follow` (plus `get_low_res_file_id_no_follow` and `get_high_res_file_id_no_follow` on Windows) to get the ID of a symlink or reparse point itself instead of its target [#716]
- FEATURE: add `get_file_id_from_file` (plus `get_low_res_file_id_from_file` and `get_high_res_file_id_from_file` on Windows) to get the ID from an already opened file

[#716]: https://github.com/notify-rs/notify/pull/716

## file-id 0.2.3 (2025-08-03)
- CHANGE: implement `AsRef<FileId>` for `FileId` [#664]

[#664]: https://github.com/notify-rs/notify/pull/664

## file-id 0.2.2 (2024-10-25)

- CHANGE: get file stats without read permission [#625]

[#625]: https://github.com/notify-rs/notify/issues/625

## file-id 0.2.1 (2023-08-21)

- CHANGE: remove serde binary experiment opt-out after it got removed [#530]

[#530]: https://github.com/notify-rs/notify/pull/530

## file-id 0.2.0 (2023-08-18)

- CHANGE: opt-out of the serde binary experiment by restricting it to < 1.0.172 [#528]
- CHANGE: license changed to dual-license of MIT OR Apache-2.0 [#520]
- CHANGE: switch from winapi to windows-sys [#494]
- CHANGE: turn FileId struct into an enum [#494]
- FEATURE: support for high resolution file ids on Windows using GetFileInformationByHandleEx [#494]

[#494]: https://github.com/notify-rs/notify/pull/494
[#520]: https://github.com/notify-rs/notify/pull/520
[#528]: https://github.com/notify-rs/notify/pull/528

## file-id 0.1.0 (2023-05-17)

Utility for reading inode numbers (Linux, MacOS) and file IDs (Windows). [#480]

[#480]: https://github.com/notify-rs/notify/pull/480
