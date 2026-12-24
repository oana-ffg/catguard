# CatGuard for Windows

CatGuard for Windows (`windows/`) is a native, lightweight Rust Win32
system-tray application with full feature parity with the macOS app.

## Design Goals & Threat Model

- **Feline threat model only:** Blocks accidental physical keyboard and pointer
  input while allowing trusted synthetic Computer Use events through. Not
  human security and not a replacement for locking Windows (`Win+L`).
- **Low overhead:** Native Rust + Win32 (`windows` crate), single standalone
  executable, zero external runtime dependencies, targeting ~5–15 MB RAM.
- **User-session only, fail-open:** Installs user-session `WH_KEYBOARD_LL` and
  `WH_MOUSE_LL` hooks plus Raw Input (`WM_INPUT`) for unclamped mouse deltas.
  No kernel driver, no root/admin service. Process exit or crash immediately
  unhooks and restores physical input. `Ctrl+Alt+Del` is never interceptable
  and remains an emergency recovery path.
- **Physical vs synthetic boundary:** Physical input has
  `LLKHF_INJECTED == 0` / `LLMHF_INJECTED == 0` (and `LLKHF_LOWER_IL_INJECTED == 0`).
  Synthetic `SendInput` / Computer Use events carry the injected flag and pass
  through unchanged.
- **Elevated-window caveat (UIPI):** Because CatGuard runs unprivileged in the
  user session, Windows UIPI prevents a standard-integrity process from
  intercepting input targeted at elevated (Administrator) windows or UAC Secure
  Desktop prompts.

## Feature Parity with macOS

- **System tray icon & menu:** Four states matching macOS — green paw (input
  active), red lock (guarded), green open lock (bypassed), orange warning
  (unavailable).
- **Manual arm latch:** Survives remote webhook changes; clears only on circle,
  rescue phrase, or app exit.
- **Circle bypass:** Exact same `PointerCircleDetector` algorithm fed by
  unclamped relative mouse deltas (`WM_INPUT` Raw Input, with `WH_MOUSE_LL`
  delta fallback), toggleable in Settings.
- **Fallback rescue phrase:** 4–32 ASCII letters (default `catguard`), matched
  from physical ANSI/QWERTY hardware scan codes (`scanCode` / Set 1 make codes,
  ignoring extended `E0` keys and active keyboard layout), stored in Windows
  Credential Manager (`CatGuard/rescue-phrase`).
- **5-minute idle re-arm:** After bypassing an active remote webhook trigger,
  re-arms after five continuous minutes without physical input.
- **Session summary notifications:** Native Windows toast notifications on
  session end with separate blocked key-down and pointer-click counts plus
  bypass timestamps when nonzero.
- **Start at login:** `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
- **Bidirectional HMAC-SHA256 webhooks:** Exact protocol parity with
  [WEBHOOKS.md](WEBHOOKS.md), secrets in Windows Credential Manager
  (`CatGuard/webhooks/...`), disabled by default, default port `38471`.
- **Settings, About, and Report Issue:** Native Win32 windows, including the
  exact proof-of-work `https://issue-intake.firefungames.workers.dev` issue
  submission flow with allowlisted-only diagnostics preview.

## Unsigned Binaries & Ed25519 Auto-Updater

Windows builds are distributed unsigned (no paid Authenticode certificate),
matching CatGuard's open-source "inspect and build from source" recommendation.

- **Cryptographic update trust:** Updates are verified with **Ed25519** using
  the exact same publisher public key embedded in macOS
  (`2kl7jhY6yzrSloV7OFVWKZR9QstzFz3oYHzohDOV9A0=`) plus SHA-256 and exact byte
  length before any file is extracted or staged.
- **Feed URL:**
  `https://github.com/oana-ffg/catguard/releases/latest/download/windows-appcast.json`
- **Feed schema (`windows-appcast.json`):**

```json
{
  "version": "0.4.0",
  "build": 5,
  "pubDate": "2026-12-25T12:00:00Z",
  "minimumWindowsBuild": 19041,
  "url": "https://github.com/oana-ffg/catguard/releases/download/v0.4.0/CatGuard-0.4.0-windows-x86_64.zip",
  "length": 4194304,
  "sha256": "<64 lowercase hex>",
  "edSignature": "<base64 64-byte Ed25519 signature over the exact ZIP archive bytes>"
}
```

- **Allowed download hosts:** HTTPS only on `github.com`,
  `objects.githubusercontent.com`, and `release-assets.githubusercontent.com`.
- **Update safety gate:** Automatic and manual installations wait until all
  guard activation reasons (Manual Arm and every active remote webhook source)
  are inactive, including during bypass or unavailable hook states. Quitting is
  never blocked.
- **Safe Windows swap:** Because Windows locks a running `.exe`, the verified
  new binary is extracted to `%LOCALAPPDATA%\CatGuard\updates\staged\CatGuard.exe`
  (rejecting any path traversal or extra unexpected files) and launched with
  `--apply-update <parent_pid> <target_exe_path>`, which waits for the parent
  process to exit, atomically replaces `<target_exe_path>`, and relaunches it.
- **Windows Defender / SmartScreen note:** Unsigned executables that install
  global input hooks and self-update can trigger SmartScreen on first manual
  download or Defender heuristic warnings. Building from source or adding a
  Defender exclusion for `%LOCALAPPDATA%\CatGuard` avoids false positives on
  personal machines.
