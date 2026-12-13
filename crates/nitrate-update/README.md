# nitrate-update

Update checks and self-update handoff for [Nitrate](https://github.com/rennerdo30/nitrate): GitHub release discovery, SemVer ordering with beta and stable channels, platform asset matching (Windows NSIS setup and macOS `.app` bundle zip), `SHA256SUMS.txt` verification, bounded HTTPS downloads, and atomic macOS `.app` bundle replacement. On Windows downloads go through WinHTTP, so system proxy settings apply; on macOS and Linux they go through the system `curl`. Only GitHub hosts for this repository are contacted.

Part of the Nitrate media player and published for it; the API follows Nitrate's needs and may change between versions. MIT licensed.
