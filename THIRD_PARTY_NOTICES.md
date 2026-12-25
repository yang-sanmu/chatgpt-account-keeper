# Third-Party Notices

Doppel (formerly ChatGPT Account Keeper) is licensed under GNU AGPL-3.0-only. The AGPL does not replace the licenses of the independent components listed below.

Exact dependency versions are recorded in the workspace `Cargo.lock` (Rust core and Tauri shell), `app/package-lock.json` (bundled frontend assets), and `build/runtime-versions.json` (pinned `mihomo` binary).

## Components distributed with the application

| Component | Version | License | Source |
| --- | --- | --- | --- |
| mihomo | 1.19.29 | GPL-3.0 | https://github.com/MetaCubeX/mihomo/tree/v1.19.29 |
| russh | 0.66.2 | Apache-2.0 | https://github.com/warp-tech/russh |
| qrcode | 0.14.1 | MIT or Apache-2.0 | https://github.com/kennytm/qrcode-rust |
| Tauri | 2.13 | Apache-2.0 or MIT | https://github.com/tauri-apps/tauri |
| wry | 0.58 | Apache-2.0 or MIT | https://github.com/tauri-apps/wry |
| tao | 0.38 | Apache-2.0 | https://github.com/tauri-apps/tao |
| React | 19.2 | MIT | https://github.com/facebook/react |
| Lucide Icons (including Feather-derived icons) | 1.34 | ISC and MIT | https://github.com/lucide-icons/lucide |
| Radix UI primitives, Zustand, Tailwind CSS | see `app/package-lock.json` | MIT | https://www.npmjs.com |
| Rust standard library and crates (`rusqlite`, `tokio`, `reqwest`, `async-imap`, `yaml-rust2`, etc.) | see `Cargo.lock` | Apache-2.0, MIT, BSD, or ISC | https://crates.io |

The Tauri application renders through the platform WebView rather than bundling a browser engine or JavaScript runtime: Microsoft Edge WebView2 on Windows (a Microsoft-distributed OS component), WKWebView on macOS, and WebKitGTK 4.1 on Linux (supplied by the distribution, declared as a package dependency). None of these is redistributed by this project.

The exact `mihomo` GPL-3.0 license text and `runtime-versions.json` are installed under `licenses/`. Releases also attach the corresponding `mihomo` source archive. See `SOURCE.md` for source locations and build instructions.

The optional VPS installer uses the SagerNet APT repository to install [sing-box](https://github.com/SagerNet/sing-box) on the selected remote host. The desktop package embeds the setup script. It does not distribute the sing-box executable. The TLS tests use [rcgen](https://github.com/rustls/rcgen) under MIT or Apache-2.0.

## Key license notices

### Lucide Icons (ISC) and Feather-derived icons (MIT)

Copyright (c) 2026 Lucide Icons and Contributors

Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted, provided that the above copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

Some Lucide geometries used by the application are derived from Feather Icons.

Copyright (c) 2013-2023 Cole Bemis

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

## Trademarks and services

Google Chrome, Microsoft Edge, ChatGPT, OpenAI, Apple, iCloud, GitHub, and other names are trademarks of their respective owners. Their mention describes interoperability only and does not imply endorsement, sponsorship, or affiliation. Use of any network service remains subject to that service's terms.

If the lock files and this summary differ, the exact lock files (`Cargo.lock`, `app/package-lock.json`, `build/runtime-versions.json`) and upstream license notices control.
