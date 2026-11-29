//! OS integration abstractions: SMTC / MPRIS2, system keyring, paths, single-instance lock, and crash reports.
// Note: `unsafe_code` is set to `deny` via workspace lints (rather than `forbid`) to allow
// documented OS handle interop (e.g. HWND for SMTC on Windows), per architecture section 2.1.
