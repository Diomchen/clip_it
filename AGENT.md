# ClipIt Project Memory

## Purpose

ClipIt is a small, fast Rust LAN file-transfer tool designed around the native
file-manager context menu on Windows and macOS. It must coexist with Synergy 3
and LocalSend by using its own process names, configuration, discovery marker,
and ports. That coexistence is at the process/port level; on macOS the KVM input
capture must not run while Synergy's capture does (see the maintenance note
below).

## Current Stage

- The command-line/daemon MVP and Windows/macOS packaging pipeline are complete.
- Protocol v3 includes sender identity, a persistent trusted-device list, and a
  loopback-only confirmation page for unknown senders.
- The desktop executable provides a Windows tray / macOS menu-bar controller,
  login startup, loopback settings, and automatic text/file clipboard sync.
- Protocol v4 adds resumable 32 MiB chunks, four parallel transfer streams,
  a LAN benchmark command, and a live device-bubble settings view.
- Version 0.5 adds signed automatic updates and a native Windows 11 top-level
  `IExplorerCommand` menu; do not introduce a bundled browser runtime.
- Post-0.5 work adds a QR "send to phone" flow (token-protected LAN HTTP share
  in the `phone` module with streamed stored-ZIP downloads) and rebuilds the
  picker and settings pages as a shared glitch-art "signal rack" console. The
  picker/settings UI stays loopback-only; only the phone share listener binds
  LAN interfaces.
- The planned milestone list is complete. Future priorities should be driven by
  explicit product requirements rather than inferred here.
- Cross-screen keyboard/mouse sharing (KVM) is in development against
  `docs/kvm-design.md`. Milestone M1 (binary input wire protocol, self-healing
  receiver, UDP session, latency benchmark) is implemented in the `kvm` module.
  Both platform backends now exist: macOS (`CGEventTap` / `CGEventPost`) and
  Windows (Raw Input + low-level hooks / `SendInput` scancodes). On each host
  `clip-it kvm probe` and `kvm selftest` pass, but the M2/M3 exit criterion —
  two machines actually sharing input across screens — has not been verified.

## Technical Direction

- Rust stable with Cargo.
- Tokio for asynchronous networking and file I/O.
- Dedicated ClipIt discovery and transfer ports; do not reuse LocalSend or
  Synergy protocols, service names, or configuration locations.
- Bind the transfer service on LAN interfaces, but bind any picker/control UI
  only to loopback.
- Treat all peers and filenames as untrusted input. Prevent path traversal and
  write incomplete data to temporary files before atomic rename.

## Expected Commands

- `cargo build` / `cargo build --release`
- `cargo test`
- `cargo fmt --all -- --check`
- `cargo clippy --all-targets --all-features -- -D warnings`

The commands above only cover the current host's platform code: the KVM capture
and injection backends are behind `cfg(target_os = ...)`, so a macOS machine
never compiles the Windows backend and vice versa. Cross-check the other
platform before pushing. `blake3/pure` swaps in the pure-Rust implementation so
no foreign assembler is needed; it changes nothing about this crate's code.

- `rustup target add x86_64-pc-windows-msvc`
- `cargo clippy --target x86_64-pc-windows-msvc --all-targets --features blake3/pure -- -D warnings`

## Maintenance Guide

- Protocol types and framing belong in a small protocol module.
- LAN discovery belongs in a discovery module.
- File sending/receiving belongs in a transfer module.
- Windows and macOS context-menu integration belongs in platform-specific
  modules and must be idempotent.
- KVM input code belongs in the `kvm` module and follows hot-path rules: use
  dedicated `std::thread`s rather than tokio, and keep heap allocation,
  `serde_json`, locks, and logging I/O out of the per-event path. The input wire
  format is hand-rolled little-endian binary; never reuse the length-prefixed
  JSON framing from the transfer module for it.
- Both KVM backends must filter their own injected events, or A's injection is
  captured by B and sent back to A as an amplifying loop. macOS tags
  `EVENT_SOURCE_USER_DATA`; Windows tags `SendInput`'s `dwExtraInfo`, which
  reappears in Raw Input's `ulExtraInformation`. The system's `LLMHF_INJECTED`
  flag covers only the hook path — Raw Input does not participate in the hook
  chain and never sees it.
- On macOS, an `CGEventTap` in drop mode prevents events from reaching any tap
  further down the same HID chain, so ClipIt KVM's capture must not run while
  Synergy 3 (or any other `CGEventTap`-based input tool) is capturing. Running
  both surfaces as a frozen machine with cursor movement but dead clicks.
  Windows is unaffected: Raw Input is broadcast to every registrant and
  low-level hooks pass through `CallNextHookEx`. Consider refusing to start the
  macOS KVM capture when Synergy is running.
- Never commit certificates, pairing secrets, or machine-specific paths.

## Security and Performance Positioning

- ClipIt targets trusted private LANs and intentionally keeps file payloads
  unencrypted to minimize CPU work, protocol overhead, and implementation size.
- Keep BLAKE3 integrity checks, strict path validation, temporary-file writes,
  and loopback-only control UI enabled.
- A future lightweight device allowlist or confirmation mechanism may prevent
  accidental transfers, but transport encryption is not on the roadmap unless
  the product requirements change.
- Open question, not yet decided: the KVM input channel carries keystrokes
  (passwords included) at roughly 576 kbit/s, so the throughput argument above
  does not apply to it. `docs/kvm-design.md` §9.4 proposes mandatory
  authentication and encryption for that channel only, leaving file payloads
  unencrypted. Do not implement either side of this until the product owner
  decides. Until then the wire format rejects packets carrying the reserved
  `ENCRYPTED` flag.
