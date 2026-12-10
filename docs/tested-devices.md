# Tested devices

`iph` targets real physical iPhones running **iOS 27 or later**. This page tracks devices verified by the maintainer or reported in pull requests, issues, and external test runs, alongside what has not been verified yet.

If you have tested `iph` on another model, iOS version, or host setup, feel free to open a pull request to add a row.

## Verified by the maintainer

| Model (identifier) | iOS | Host OS | Transport | Verified scope |
|---|---|---|---|---|
| **iPhone 15 Pro Max** (`iPhone16,2`) | 27.0.1, 27.2.1 | macOS | USB, LAN Wi-Fi, direct IPv6 | Full acceptance suite on 27.0.1 (`doctor`, `setup`, `read`, `tap`, `type`, `scroll`, `swipe`, `pinch`, `key`, `launch`, `screenshot`, `dnd`, `script`/`run`, Claude Code & Codex MCP); `devices` and `read` on 27.2.1 ([PR #7](https://github.com/HyunSeob/iphone-cli/pull/7), [PR #12](https://github.com/HyunSeob/iphone-cli/pull/12)) |
| **iPhone 13 Pro** (`iPhone14,2`) | 27.2.1 | macOS, Windows 11 | macOS USB & Wi-Fi; Windows wired LAN → Wi-Fi (direct IP) | `doctor`, `connect`, `devices`, `read`, `tap`, `scroll`, `pinch`, `screenshot`, `record`, `script`, MCP ([PR #7](https://github.com/HyunSeob/iphone-cli/pull/7), [PR #12](https://github.com/HyunSeob/iphone-cli/pull/12)) |
| **iPhone Duo** (`iPhone19,4`) | 27.2, 27.2.1 | Windows 11, macOS (Apple Silicon) | Windows USB (27.2); macOS Wi-Fi & Tailscale VPN (RemotePairing, 27.2.1) | `doctor`, `connect`, `read`, `tap`, `type`, `scroll`, `swipe`, `script`, MCP; folded cover screen and unfolded inner display in portrait and landscape (`rot90`, `rot270`), including landscape `screenshot` and `record` ([PR #6](https://github.com/HyunSeob/iphone-cli/pull/6), [PR #12](https://github.com/HyunSeob/iphone-cli/pull/12), [PR #13](https://github.com/HyunSeob/iphone-cli/pull/13), [PR #14](https://github.com/HyunSeob/iphone-cli/pull/14)) |

## Reported in PRs, issues, and external tests

| Model (identifier) | iOS | Host OS | Transport | Reported scope & reference |
|---|---|---|---|---|
| **iPhone 12 Pro Max** (`iPhone13,4`) | 27.2.1 | macOS | Wi-Fi | `tap`, `screenshot`, and `type` after allowing Paste from Other Apps ([Issue #5](https://github.com/HyunSeob/iphone-cli/issues/5), [PR #6](https://github.com/HyunSeob/iphone-cli/pull/6)) |
| **iPhone 16 Pro** (`iPhone17,1`) | 27.2.1 | macOS (Apple Silicon) | USB, Wi-Fi | `launch` args/env, `syslog`, `pinch`, and MP4 `record` over Wi-Fi ([PR #8](https://github.com/HyunSeob/iphone-cli/pull/8)–[#11](https://github.com/HyunSeob/iphone-cli/pull/11)); 13/13 `iph` mode checks over USB in [`iphone-pilot`](https://github.com/cuongtranba/iphone-pilot/blob/main/docs/probe-results.md) (`doctor`, `read`, `tap`, `scroll`, `swipe`, `type`, `screenshot`) |
| **iPhone 16e** (`iPhone17,5`) | 27.2.1 | macOS (Apple Silicon) | Tailscale VPN (RemotePairing) | `connect`, re-pairing, `screenshot`, `read`, and `tap` over VPN; cellular-only refused connection ([PR #13](https://github.com/HyunSeob/iphone-cli/pull/13)) |
| **iPhone 17 Pro Max** (`iPhone18,2`) | 27.2 | macOS (Intel) | USB, LAN Wi-Fi | `doctor`, `read`, `tap`, `launch`, and `apps` over USB and Wi-Fi ([Issue #3](https://github.com/HyunSeob/iphone-cli/issues/3), [PR #4](https://github.com/HyunSeob/iphone-cli/pull/4)) |
| **iPhone Duo** (`iPhone19,4`) | 27.2.1 | macOS | USB, Wi-Fi | Folded/unfolded input, `screenshot`, `record`, and gestures while recording ([PR #11](https://github.com/HyunSeob/iphone-cli/pull/11), [PR #12](https://github.com/HyunSeob/iphone-cli/pull/12)) |
| **Unidentified iPhone model** | 27.2.1 | Windows 11 Pro | USB, Wi-Fi (via `netmuxd`) | `doctor` and a ~9-minute script run ([Issue #2](https://github.com/HyunSeob/iphone-cli/issues/2)) |

## Not yet verified

- **iOS 26 and earlier:** Touch and keyboard input rely on `com.apple.coredevice.displayservice`, introduced in iOS 27. No real-device `iph` run on iOS 26 or earlier has been tested.
- **Automatic developer disk image installation:** Download and SHA-256 verification are implemented, but fresh installation onto a phone without an already-mounted developer disk image has not been verified on a real device.
- **Windows 10:** All confirmed Windows real-device tests were on Windows 11 (x64).
- **Orientation edge cases:** Landscape orientation on single-display phones is out of scope, and upside-down rotation (`rot180`) on dual-display phones has not been measured.
- **Other iOS versions:** Accessibility attribute numbering may differ on untested iOS versions (check with `iph read --raw`).
