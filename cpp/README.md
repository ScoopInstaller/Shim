# C++ Shim Development Guide

Usage: [../README.md](../README.md). Normative contract: [../SPEC.md](../SPEC.md). Design rationale: [../RATIONALE.md](../RATIONALE.md).

## Overview

Native C++ shim, statically linked, zero runtime dependencies. Supports x86, x64, and arm64.

## Prerequisites

| Tool | Local dev | CI (GHA) |
|------|-----------|----------|
| **Zig 0.17.0** | Default | Required |
| **MSBuild + VC++ v145** | Optional (VS 2026) | |

## Build

```pwsh
cd cpp

# Single target
.\build.ps1 -Target x64

# Explicit tool
.\build.ps1 -Target x64 -Tool MSBuild

# All targets
.\build.ps1

# Output: bin/{x86|x64|arm64}/shim.exe
```

## Test

```pwsh
..\test\run-tests.ps1 -ShimExe bin\x64\shim.exe
```

## Conventions

- C++20, built through Zig's C++ frontend rather than MSBuild in the default workflow
- `wstring_view` for parsing; never pass `.data()` to a C string function (`_wcsicmp`, `wcscmp`, ...), because a view is not null-terminated
- `[[nodiscard]]` on every function that returns a value
- `[[likely]]` / `[[unlikely]]` on branches whose outcome is known
